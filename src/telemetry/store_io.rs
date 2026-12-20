//! Cumulative log traffic, including metadata read separately from decoded frames.
#[derive(Clone, Copy, Default, serde::Serialize)]
pub struct JournalIo {
    pub metadata_read_bytes: u64,
    pub payload_read_bytes: u64,
    pub total_written_bytes: u64,
    pub records_read: u64,
    pub records_written: u64,
    pub sync_attempts: u64,
    pub syncs: u64,
    pub rotations: u64,
    pub tail_repairs: u64,
}
impl JournalIo {
    pub(crate) fn read_bytes(self) -> u64 {
        self.metadata_read_bytes + self.payload_read_bytes
    }
    pub(crate) fn include(&mut self, other: Self) {
        self.metadata_read_bytes += other.metadata_read_bytes;
        self.payload_read_bytes += other.payload_read_bytes;
        self.total_written_bytes += other.total_written_bytes;
        self.records_read += other.records_read;
        self.records_written += other.records_written;
        self.sync_attempts += other.sync_attempts;
        self.syncs += other.syncs;
        self.rotations += other.rotations;
        self.tail_repairs += other.tail_repairs;
    }
    pub(crate) fn operation(self) -> super::StoreOperation {
        super::StoreOperation {
            segment_read_bytes: self.read_bytes(),
            segment_written_bytes: self.total_written_bytes,
            ..Default::default()
        }
    }
}
