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
    /// Subset of metadata reads: opening header and block search on a torn log.
    #[serde(skip)]
    pub(crate) recovery_scan_bytes: u64,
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
        self.recovery_scan_bytes += other.recovery_scan_bytes;
    }
    pub(crate) fn operations(self) -> Vec<super::StoreOperation> {
        let mut operations = Vec::new();
        if self.recovery_scan_bytes != 0 {
            operations.push(super::StoreOperation {
                segment_read_bytes: self.recovery_scan_bytes,
                ..Default::default()
            });
        }
        operations.push(super::StoreOperation {
            segment_read_bytes: self.read_bytes() - self.recovery_scan_bytes,
            segment_written_bytes: self.total_written_bytes,
            ..Default::default()
        });
        operations
    }
}
