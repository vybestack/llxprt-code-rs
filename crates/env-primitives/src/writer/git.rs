//! Read-only, deliberately narrow standalone repository format. No Git
//! subprocess, repository discovery, hooks, includes, alternates or network.
use super::*;
const CHANGED: &str = "git_changed";

pub(super) fn verify(g: &Git) -> Result<()> {
    // Reject any directory alias before even probing children for unsupported
    // metadata. Only the local standalone layout is meaningful here.
    for name in ["refs", "refs/heads", "objects"] {
        identity(&g.common.join(name))?;
    }
    let info = g.common.join("objects/info");
    if occupied(&info)? {
        identity(&info)?;
    }
    for name in [
        "commondir",
        "config.worktree",
        "packed-refs",
        "refs/replace",
        "objects/info/alternates",
    ] {
        if occupied(&g.common.join(name))? {
            return Err(CHANGED);
        }
    }
    verify_files(g, |name| metadata_file(&g.common.join(name)))
}
fn metadata_file(path: &Path) -> Result<Vec<u8>> {
    const MAX: u64 = 65536;
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| CHANGED)?;
    let m = f.metadata().map_err(|_| CHANGED)?;
    // SAFETY: getuid has no preconditions. Reject aliases and mutable shared files.
    if !m.is_file()
        || m.len() > MAX
        || m.nlink() != 1
        || m.uid() != unsafe { libc::getuid() }
        || m.mode() & 0o022 != 0
        || path.canonicalize().ok().as_deref() != Some(path)
    {
        return Err(CHANGED);
    }
    let mut bytes = Vec::new();
    f.take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| CHANGED)?;
    if bytes.len() as u64 != m.len() {
        return Err(CHANGED);
    }
    Ok(bytes)
}
fn branch_valid(branch: &str) -> bool {
    !branch.starts_with('-')
        && !branch.ends_with('.')
        && !branch.contains("..")
        && branch.split('/').all(|s| {
            !s.is_empty()
                && !s.starts_with('.')
                && !s.ends_with(".lock")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}
fn config_valid(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut lines = text.lines().map(str::trim_ascii);
    if lines.next() != Some("[core]") {
        return false;
    }
    let mut format = false;
    let mut nonbare = false;
    for line in lines {
        match line {
            "repositoryformatversion = 0" => format = true,
            "bare = false" => nonbare = true,
            "filemode = true"
            | "filemode = false"
            | "logallrefupdates = true"
            | "ignorecase = true"
            | "precomposeunicode = true" => (),
            _ => return false,
        }
    }
    format && nonbare
}
fn verify_files(g: &Git, read: impl Fn(&str) -> Result<Vec<u8>>) -> Result<()> {
    if !branch_valid(&g.branch)
        || g.head.len() != 40
        || !g
            .head
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        || !config_valid(&read("config")?)
    {
        return Err(CHANGED);
    }
    let branch = format!("refs/heads/{}", g.branch);
    if read("HEAD")? != format!("ref: {branch}\n").as_bytes()
        || read(&branch)? != format!("{}\n", g.head).as_bytes()
    {
        return Err(CHANGED);
    }
    let object = read(&format!("objects/{}/{}", &g.head[..2], &g.head[2..]))?;
    verify_commit(&object, &g.head)
}
#[link(name = "z")]
unsafe extern "C" {
    fn uncompress2(
        out: *mut u8,
        size: *mut libc::c_ulong,
        input: *const u8,
        len: *mut libc::c_ulong,
    ) -> libc::c_int;
    fn CC_SHA1(input: *const u8, len: u32, out: *mut u8) -> *mut u8;
}
// Validate Git's existing SHA-1 object ID, not a signature or a trust root.
fn verify_commit(object: &[u8], expected: &str) -> Result<()> {
    let mut raw = vec![0; 65536];
    let mut size = raw.len() as libc::c_ulong;
    let mut len = object.len() as libc::c_ulong;
    let mut hash = [0u8; 20];
    // SAFETY: input/output lengths match their buffers. zlib updates size
    // on success; CommonCrypto consumes that prefix and writes 20 bytes.
    unsafe {
        if uncompress2(raw.as_mut_ptr(), &mut size, object.as_ptr(), &mut len) != 0
            || len as usize != object.len()
            || CC_SHA1(raw.as_ptr(), size as u32, hash.as_mut_ptr()).is_null()
        {
            return Err(CHANGED);
        }
    }
    raw.truncate(size as usize);
    let sep = raw.iter().position(|b| *b == 0).ok_or(CHANGED)?;
    let body = &raw[sep + 1..];
    let digest: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    if digest != expected
        || raw[..sep] != *format!("commit {}", body.len()).as_bytes()
        || !body.starts_with(b"tree ")
    {
        return Err(CHANGED);
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn existing_branch_changed_branch_and_missing_object() {
        // In-memory loose commit with an empty tree. Never create/edit a repository.
        let object = vec![
            120, 156, 133, 204, 81, 10, 194, 48, 12, 128, 225, 61, 247, 20, 121, 23, 36, 171, 89,
            105, 97, 136, 135, 240, 2, 77, 155, 178, 192, 230, 160, 100, 226, 241, 29, 94, 192,
            255, 249, 227, 47, 251, 182, 169, 193, 120, 195, 193, 186, 8, 16, 71, 63, 213, 18, 200,
            23, 14, 194, 41, 99, 64, 153, 136, 91, 172, 33, 249, 24, 27, 139, 80, 66, 114, 249,
            176, 101, 239, 240, 132, 217, 30, 77, 63, 118, 116, 185, 234, 235, 157, 87, 173, 119,
            24, 225, 130, 103, 174, 252, 238, 38, 255, 156, 179, 174, 121, 117, 95, 0, 50, 43, 103,
        ];
        let g = Git {
            branch: "runtime/r5".into(),
            head: "4fa96bc2c3b974eda43c6aaefd099199958351fb".into(),
            common: "metadata".into(),
        };
        let check = |branch: &str, object: &[u8]| {
            verify_files(&g, |name| match name {
                "config" => Ok(b"[core]\n\trepositoryformatversion = 0\n\tbare = false\n".to_vec()),
                "HEAD" => Ok(format!("ref: refs/heads/{branch}\n").into_bytes()),
                "refs/heads/runtime/r5" => Ok(format!("{}\n", g.head).into_bytes()),
                "objects/4f/a96bc2c3b974eda43c6aaefd099199958351fb" => Ok(object.to_vec()),
                _ => Err(CHANGED),
            })
        };
        check("runtime/r5", &object).unwrap();
        assert_eq!(check("runtime/r4", &object), Err(CHANGED));
        assert_eq!(check("runtime/r5", &[]), Err(CHANGED));
    }
}
