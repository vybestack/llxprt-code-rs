//! Staging a generation's prefix artifacts: one new pack for sealed records, hard links
//! (or checked copies) of unchanged packs, the index, the metadata and the proof.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write as _};
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::sync::Arc;

use serdes_ai::core::ModelRequest;
use sha2::Digest as _;

use super::frame::{
    record_hasher, seal_record, stored_len, Digest, Origin, FRAMES_PURPOSE, FRAME_OVERHEAD,
    FRAME_PAYLOAD, ZERO,
};
use super::index::{encode_index, Row, DISTINCT_RECORDS_MAX, INDEX_FILE_MAX};
use super::meta::{
    hex, pack_name, Artifact, BranchEntry, Head, Meta, PackMeta, PrefixProof, INDEX_FILE,
    META_FILE, META_FILE_MAX,
};
use super::store::{
    PackFile, PrefixStore, PACKS_MAX, PACK_BYTES_MAX, PREFIX_ARRAY_BYTES_MAX, PREFIX_RECORDS_MAX,
};
use crate::session::context_publish::link_committed;
use crate::session::context_recover::write_artifact;
use crate::session::log::round_archive::branch_handle;
use crate::session::open_regular_at;
use crate::session::payload_crypto::PayloadWriter;

/// The leading run of an existing chain a new head keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reuse {
    pub count: u64,
    pub array_len: u64,
    pub tail: Digest,
}

impl Reuse {
    pub(crate) const EMPTY: Reuse = Reuse {
        count: 0,
        array_len: 2,
        tail: ZERO,
    };
}

/// What one publication seals: `records` follow the reused run under `epoch`.
pub(crate) struct PrefixWrite<'a> {
    pub branch: &'a str,
    pub epoch: u64,
    pub base: Option<(String, u64)>,
    pub reuse: Reuse,
    pub records: &'a [ModelRequest],
}

pub(crate) struct StageTarget<'a> {
    /// The session directory, which owns the nonce reservation.
    pub session: &'a openat::Dir,
    pub dir: &'a openat::Dir,
    pub stage: &'a Path,
    pub committed: &'a Path,
    pub generation: u64,
}

/// A prefix state that exists only in the stage until the generation is committed.
pub(crate) struct StagedPrefix {
    meta: Meta,
    rows: HashMap<Digest, Row>,
    packs: BTreeMap<u32, Arc<PackFile>>,
    dictionary: HashMap<[u8; 16], String>,
    pub(crate) proof: PrefixProof,
}

fn invalid(message: &str) -> String {
    format!("request prefix {message}")
}

impl PrefixStore {
    pub(crate) fn stage(
        &self,
        target: &StageTarget<'_>,
        write: Option<&PrefixWrite<'_>>,
    ) -> Result<StagedPrefix, String> {
        let mut meta = self.meta.clone();
        let mut dictionary = self.dictionary.clone();
        let mut rows = self.rows.clone();
        let mut sources: HashMap<u32, Arc<PackFile>> = self
            .packs
            .iter()
            .map(|(number, pack)| (*number, Arc::clone(pack)))
            .collect();
        let mut staged_new: BTreeSet<u32> = BTreeSet::new();
        if let Some(write) = write {
            self.seal(
                target,
                write,
                &mut meta,
                &mut dictionary,
                &mut rows,
                (&mut sources, &mut staged_new),
            )?;
        }
        retain_reachable(&meta, &mut rows)?;
        if rows.len() > DISTINCT_RECORDS_MAX {
            return Err(invalid(
                "holds more distinct records than one generation may",
            ));
        }
        let (used, staged_packs) =
            settle_packs(target, &mut meta, &mut rows, &sources, &staged_new)?;
        target
            .dir
            .open_file(".")
            .and_then(|directory| directory.sync_all())
            .map_err(|error| invalid(&format!("sync staging directory failed: {error}")))?;
        meta.packs = used
            .iter()
            .map(|number| PackMeta {
                number: *number,
                len: staged_packs[number].len,
            })
            .collect();
        meta.branches = branch_entries(&mut dictionary, &rows);
        let mut sorted: Vec<&Row> = rows.values().collect();
        sorted.sort_by_key(|row| row.digest);
        let index = encode_index(&sorted);
        let meta_bytes = meta.encode().map_err(|error| error.to_string())?;
        if index.len() > INDEX_FILE_MAX || meta_bytes.len() > META_FILE_MAX {
            return Err(invalid("metadata exceeds its artifact limit"));
        }
        write_artifact(target.dir, target.stage, META_FILE, &meta_bytes)?;
        write_artifact(target.dir, target.stage, INDEX_FILE, &index)?;
        let proof = PrefixProof::sign(
            &self.manifest_key,
            &self.session,
            target.generation,
            Artifact::of(&meta_bytes),
            Artifact::of(&index),
        );
        Ok(StagedPrefix {
            meta,
            rows,
            packs: staged_packs,
            dictionary,
            proof,
        })
    }

    fn seal(
        &self,
        target: &StageTarget<'_>,
        write: &PrefixWrite<'_>,
        meta: &mut Meta,
        dictionary: &mut HashMap<[u8; 16], String>,
        rows: &mut HashMap<Digest, Row>,
        packs: (&mut HashMap<u32, Arc<PackFile>>, &mut BTreeSet<u32>),
    ) -> Result<(), String> {
        let (sources, staged_new) = packs;
        let handle = register_branch(dictionary, write.branch)?;
        let mut tip = write.reuse;
        if !write.records.is_empty() {
            let number = meta.next_pack;
            meta.next_pack = number
                .checked_add(1)
                .ok_or_else(|| invalid("pack numbers exhausted"))?;
            let offset = self.write_pack(target, write, (number, handle), rows, &mut tip)?;
            let pack = PackFile::open(target.dir, number, offset).map_err(|e| e.to_string())?;
            sources.insert(number, Arc::new(pack));
            staged_new.insert(number);
        }
        meta.heads.insert(
            write.branch.to_string(),
            Head {
                epoch: write.epoch,
                records: tip.count,
                array_len: tip.array_len,
                tail: hex(&tip.tail),
                base: write.base.clone(),
            },
        );
        Ok(())
    }

    /// Writes the records of one write into a new pack, extending `tip` over them. Returns
    /// the pack's length.
    fn write_pack(
        &self,
        target: &StageTarget<'_>,
        write: &PrefixWrite<'_>,
        (number, handle): (u32, [u8; 16]),
        rows: &mut HashMap<Digest, Row>,
        tip: &mut Reuse,
    ) -> Result<u64, String> {
        let name = pack_name(number);
        let file = open_regular_at(
            target.dir,
            &name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
        .map_err(|error| invalid(&format!("create pack failed: {error}")))?;
        let mut out = BufWriter::with_capacity(FRAME_PAYLOAD + FRAME_OVERHEAD, file);
        let mut writer = PayloadWriter::open(target.session, FRAMES_PURPOSE)
            .map_err(|error| error.to_string())?;
        let mut offset = 0u64;
        for request in write.records {
            if tip.count >= PREFIX_RECORDS_MAX {
                return Err(invalid("holds more records than one branch and epoch may"));
            }
            let origin = Origin {
                session: &self.session,
                branch: write.branch,
                epoch: write.epoch,
                index: tip.count,
                previous: tip.tail,
            };
            let sealed = seal_record(&mut writer, &mut out, &origin, request)
                .map_err(|error| error.to_string())?;
            rows.insert(
                sealed.digest,
                Row {
                    digest: sealed.digest,
                    predecessor: tip.tail,
                    branch: handle,
                    epoch: write.epoch,
                    index: tip.count,
                    pack: number,
                    offset,
                    json_len: sealed.json_len,
                },
            );
            offset += sealed.stored;
            tip.tail = sealed.digest;
            tip.array_len += u64::from(sealed.json_len) + u64::from(tip.count != 0);
            tip.count += 1;
            if tip.array_len > PREFIX_ARRAY_BYTES_MAX {
                return Err(invalid(
                    "array exceeds the byte cap for one branch and epoch",
                ));
            }
        }
        let file = out
            .into_inner()
            .map_err(|error| invalid(&format!("write pack failed: {error}")))?;
        file.sync_all()
            .map_err(|error| invalid(&format!("sync pack failed: {error}")))?;
        drop(file);
        Ok(offset)
    }

    /// Makes a staged prefix the live one. Call only after the generation is committed.
    pub(crate) fn install(&mut self, staged: StagedPrefix) {
        self.meta = staged.meta;
        self.rows = staged.rows;
        self.packs = staged.packs;
        self.dictionary = staged.dictionary;
    }
}

/// Drops records no head reaches. A head's chain runs from its tail to the zero digest.
/// Registers the branch's handle, refusing one that already names a different branch.
fn register_branch(
    dictionary: &mut HashMap<[u8; 16], String>,
    branch: &str,
) -> Result<[u8; 16], String> {
    let handle = branch_handle(branch).0;
    match dictionary.get(&handle) {
        Some(existing) if existing != branch => {
            Err(invalid("branch handle conflicts with another branch"))
        }
        Some(_) => Ok(handle),
        None => {
            dictionary.insert(handle, branch.to_string());
            Ok(handle)
        }
    }
}

/// The dictionary entries of the branches that still have records, in handle order.
fn branch_entries(
    dictionary: &mut HashMap<[u8; 16], String>,
    rows: &HashMap<Digest, Row>,
) -> Vec<BranchEntry> {
    let handles: BTreeSet<[u8; 16]> = rows.values().map(|row| row.branch).collect();
    dictionary.retain(|handle, _| handles.contains(handle));
    let mut entries: Vec<BranchEntry> = dictionary
        .iter()
        .map(|(handle, id)| BranchEntry {
            handle: hex(handle),
            id: id.clone(),
        })
        .collect();
    entries.sort_by(|left, right| left.handle.cmp(&right.handle));
    entries
}

/// The pack numbers a generation keeps and their open files.
type SettledPacks = (BTreeSet<u32>, BTreeMap<u32, Arc<PackFile>>);

/// Chooses the packs the generation keeps: the reachable ones, or one repacked pack when
/// the reachable set outgrows its limits. Returns their numbers and open files.
fn settle_packs(
    target: &StageTarget<'_>,
    meta: &mut Meta,
    rows: &mut HashMap<Digest, Row>,
    sources: &HashMap<u32, Arc<PackFile>>,
    staged_new: &BTreeSet<u32>,
) -> Result<SettledPacks, String> {
    let mut used: BTreeSet<u32> = rows.values().map(|row| row.pack).collect();
    let total: u64 = used.iter().map(|number| sources[number].len).sum();
    let mut staged_packs: BTreeMap<u32, Arc<PackFile>> = BTreeMap::new();
    if used.len() > PACKS_MAX || total > PACK_BYTES_MAX {
        let reachable: u64 = rows.values().map(|row| stored_len(row.json_len)).sum();
        if reachable > PACK_BYTES_MAX {
            return Err(invalid("reachable data exceeds the generation byte cap"));
        }
        let number = meta.next_pack;
        meta.next_pack = number
            .checked_add(1)
            .ok_or_else(|| invalid("pack numbers exhausted"))?;
        repack(rows, sources, target.dir, number)?;
        for old in staged_new {
            remove_staged_pack(target.stage, *old)?;
        }
        used = BTreeSet::from([number]);
        let len = std::fs::metadata(target.stage.join(pack_name(number)))
            .map_err(|error| invalid(&format!("repacked pack is unreadable: {error}")))?
            .len();
        staged_packs.insert(
            number,
            Arc::new(PackFile::open(target.dir, number, len).map_err(|e| e.to_string())?),
        );
    } else {
        for number in &used {
            let pack = &sources[number];
            if staged_new.contains(number) {
                staged_packs.insert(*number, Arc::clone(pack));
                continue;
            }
            let name = pack_name(*number);
            if link_committed(target.committed, target.stage, &name, Some(pack.identity)) {
                staged_packs.insert(*number, Arc::clone(pack));
            } else {
                copy_pack(&pack.file, pack.len, target.dir, &name)?;
                staged_packs.insert(
                    *number,
                    Arc::new(
                        PackFile::open(target.dir, *number, pack.len).map_err(|e| e.to_string())?,
                    ),
                );
            }
        }
        for old in staged_new.iter().filter(|number| !used.contains(number)) {
            remove_staged_pack(target.stage, *old)?;
        }
    }
    Ok((used, staged_packs))
}

fn retain_reachable(meta: &Meta, rows: &mut HashMap<Digest, Row>) -> Result<(), String> {
    let mut seen: HashSet<Digest> = HashSet::with_capacity(rows.len());
    for head in meta.heads.values() {
        let mut at = head.tail_digest().map_err(|error| error.to_string())?;
        while at != ZERO && seen.insert(at) {
            at = rows
                .get(&at)
                .ok_or_else(|| invalid("head names a record that is not in the index"))?
                .predecessor;
        }
    }
    rows.retain(|digest, _| seen.contains(digest));
    Ok(())
}

fn remove_staged_pack(stage: &Path, number: u32) -> Result<(), String> {
    std::fs::remove_file(stage.join(pack_name(number)))
        .map_err(|error| invalid(&format!("remove unused staged pack failed: {error}")))
}

/// Byte-for-byte copy of an immutable pack when a hard link is not possible.
fn copy_pack(source: &File, len: u64, dir: &openat::Dir, name: &str) -> Result<(), String> {
    let file = open_regular_at(
        dir,
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )
    .map_err(|error| invalid(&format!("create copied pack failed: {error}")))?;
    let mut out = BufWriter::with_capacity(FRAME_PAYLOAD, file);
    let mut buffer = vec![0u8; FRAME_PAYLOAD];
    let mut at = 0u64;
    while at < len {
        let n = ((len - at) as usize).min(buffer.len());
        source
            .read_exact_at(&mut buffer[..n], at)
            .map_err(|error| invalid(&format!("read pack for copy failed: {error}")))?;
        out.write_all(&buffer[..n])
            .map_err(|error| invalid(&format!("write copied pack failed: {error}")))?;
        at += n as u64;
    }
    let file = out
        .into_inner()
        .map_err(|error| invalid(&format!("write copied pack failed: {error}")))?;
    file.sync_all()
        .map_err(|error| invalid(&format!("sync copied pack failed: {error}")))
}

/// Copies every reachable record into one new pack as exact stored bytes, checking each
/// record's digest against the index, and rewrites the rows' pack and offset.
fn repack(
    rows: &mut HashMap<Digest, Row>,
    sources: &HashMap<u32, Arc<PackFile>>,
    dir: &openat::Dir,
    number: u32,
) -> Result<(), String> {
    let name = pack_name(number);
    let file = open_regular_at(
        dir,
        &name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )
    .map_err(|error| invalid(&format!("create repacked pack failed: {error}")))?;
    let mut out = BufWriter::with_capacity(FRAME_PAYLOAD + FRAME_OVERHEAD, file);
    let mut order: Vec<Row> = rows.values().copied().collect();
    order.sort_by_key(|row| (row.pack, row.offset));
    let mut buffer = vec![0u8; FRAME_PAYLOAD + FRAME_OVERHEAD];
    let mut offset = 0u64;
    for row in order {
        let source = &sources[&row.pack].file;
        let total = stored_len(row.json_len);
        let mut hash = record_hasher();
        let mut at = 0u64;
        while at < total {
            let n = ((total - at) as usize).min(buffer.len());
            source
                .read_exact_at(&mut buffer[..n], row.offset + at)
                .map_err(|error| invalid(&format!("read record for repack failed: {error}")))?;
            hash.update(&buffer[..n]);
            out.write_all(&buffer[..n])
                .map_err(|error| invalid(&format!("write repacked pack failed: {error}")))?;
            at += n as u64;
        }
        let digest: Digest = hash.finalize().into();
        if digest != row.digest {
            return Err(invalid("record digest changed while repacking"));
        }
        let moved = rows.get_mut(&row.digest).expect("row exists");
        moved.pack = number;
        moved.offset = offset;
        offset += total;
    }
    let file = out
        .into_inner()
        .map_err(|error| invalid(&format!("write repacked pack failed: {error}")))?;
    file.sync_all()
        .map_err(|error| invalid(&format!("sync repacked pack failed: {error}")))
}
