use std::{
    cell::{Cell, RefCell},
    sync::Arc,
};

use rand::{Rng, RngCore, SeedableRng};
use rand_chacha::ChaCha8Rng;
use turso_core::{Clock, IO, MonotonicInstant, OpenFlags, PlatformIO, Result, WallClockInstant};

use crate::runner::{SimIO, cli::IoBackend, clock::SimulatorClock, file::SimulatorFile};

pub(crate) struct SimulatorIO {
    pub(crate) inner: Box<dyn IO>,
    pub(crate) fault: Cell<bool>,
    pub(crate) files: RefCell<Vec<Arc<SimulatorFile>>>,
    pub(crate) rng: RefCell<ChaCha8Rng>,
    pub(crate) page_size: usize,
    seed: u64,
    latency_probability: u8,
    clock: Arc<SimulatorClock>,
}

unsafe impl Send for SimulatorIO {}
unsafe impl Sync for SimulatorIO {}

impl SimulatorIO {
    pub(crate) fn new(
        seed: u64,
        page_size: usize,
        latency_probability: u8,
        min_tick: u64,
        max_tick: u64,
        io_backend: IoBackend,
    ) -> Result<Self> {
        let inner: Box<dyn turso_core::IO> = match io_backend {
            IoBackend::Default => Box::new(PlatformIO::new()?),
            #[cfg(target_os = "linux")]
            IoBackend::IoUring => Box::new(turso_core::UringIO::new()?),
            #[cfg(target_os = "windows")]
            IoBackend::WindowsIOCP => Box::new(turso_core::WindowsIOCP::new()?),
            IoBackend::Memory => {
                panic!("Memory IO has its own impl, is not supported in SimulatorIO");
            }
        };
        let fault = Cell::new(false);
        let files = RefCell::new(Vec::new());
        let rng = RefCell::new(ChaCha8Rng::seed_from_u64(seed));
        let clock = SimulatorClock::new(ChaCha8Rng::seed_from_u64(seed), min_tick, max_tick);

        Ok(Self {
            inner,
            fault,
            files,
            rng,
            page_size,
            seed,
            latency_probability,
            clock: Arc::new(clock),
        })
    }
}

impl SimIO for SimulatorIO {
    fn inject_fault(&self, fault: bool) {
        self.fault.replace(fault);
        for file in self.files.borrow().iter() {
            file.inject_fault(fault);
        }
    }

    fn inject_fault_selective(&self, faults: &[(&str, bool)]) {
        for file in self.files.borrow().iter() {
            for (stem, fault) in faults {
                if file.path.contains(stem) {
                    file.inject_fault(*fault);
                    break;
                }
            }
        }
    }

    fn print_stats(&self) {
        for file in self.files.borrow().iter() {
            if file.path.contains("ephemeral") {
                // Files created for ephemeral tables just add noise to the simulator output and aren't by default very interesting to debug
                continue;
            }
            tracing::info!(
                "\n===========================\n\nPath: {}\n{}",
                file.path,
                file.stats_table()
            );
        }
    }

    fn syncing(&self) -> bool {
        let files = self.files.borrow();
        // TODO: currently assuming we only have 1 file that is syncing
        // `sync_completion` keeps the last sync after it finished, so only a
        // sync that has not finished is in progress.
        files.iter().any(|file| {
            file.sync_completion
                .borrow()
                .as_ref()
                .is_some_and(|c| !c.finished())
        })
    }

    fn close_files(&self) {
        self.files.borrow_mut().clear()
    }

    fn power_loss(&self) -> Result<()> {
        Err(turso_core::LimboError::InvalidArgument(
            "POWER_LOSS requires --io-backend memory".into(),
        ))
    }

    fn persist_files(&self) -> anyhow::Result<()> {
        // Files are persisted automatically
        Ok(())
    }
}

impl Clock for SimulatorIO {
    fn current_time_monotonic(&self) -> MonotonicInstant {
        MonotonicInstant::now()
    }

    fn current_time_wall_clock(&self) -> WallClockInstant {
        self.clock.now().into()
    }
}

impl IO for SimulatorIO {
    fn open_file(
        &self,
        path: &str,
        flags: OpenFlags,
        _direct: bool,
    ) -> Result<Arc<dyn turso_core::File>> {
        let inner = self.inner.open_file(path, flags, false)?;
        let file = Arc::new(SimulatorFile {
            path: path.to_string(),
            inner,
            fault: Cell::new(false),
            nr_pread_faults: Cell::new(0),
            nr_pwrite_faults: Cell::new(0),
            nr_sync_faults: Cell::new(0),
            fail_pwritev_completion_on_call: Cell::new(None),
            partial_pwritev_completion_on_call: Cell::new(None),
            fail_sync_completion_on_call: Cell::new(None),
            nr_pread_calls: Cell::new(0),
            nr_pwrite_calls: Cell::new(0),
            nr_sync_calls: Cell::new(0),
            page_size: self.page_size,
            rng: RefCell::new(ChaCha8Rng::seed_from_u64(self.seed)),
            latency_probability: self.latency_probability,
            sync_completion: RefCell::new(None),
            queued_io: RefCell::new(Vec::new()),
            clock: self.clock.clone(),
        });
        self.files.borrow_mut().push(file.clone());
        Ok(file)
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        self.files.borrow_mut().retain(|x| x.path != path);
        Ok(())
    }

    fn file_id(&self, path: &str) -> Result<turso_core::io::FileId> {
        self.inner.file_id(path)
    }

    fn step(&self) -> Result<()> {
        let now = self.current_time_wall_clock();
        for file in self.files.borrow().iter() {
            file.run_queued_io(now)?;
        }
        self.inner.step()?;
        Ok(())
    }

    fn generate_random_number(&self) -> i64 {
        self.rng.borrow_mut().random()
    }

    fn fill_bytes(&self, dest: &mut [u8]) {
        self.rng.borrow_mut().fill_bytes(dest);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use turso_core::SessionRole;

    use anyhow::Result;
    use turso_core::io::FileSyncType;
    use turso_core::{
        Completion, ConnectOpts, Connection, Database, DatabaseOpts, EncryptionKey, EncryptionOpts,
        IO, LimboError, OpenFlags, OpenOptions, PageCodec, PageCodecContext, PageCodecId,
    };
    use turso_sqlite::SqliteDialect;

    use super::SimulatorIO;
    use crate::runner::{FAULT_ERROR_MSG, SimIO, cli::IoBackend};

    fn io_uring_unavailable(error: &LimboError) -> bool {
        let message = error.to_string().to_ascii_lowercase();
        message.contains("not supported")
            || message.contains("operation not permitted")
            || message.contains("permission denied")
            || message.contains("function not implemented")
    }

    fn io_uring_or_skip(
        seed: u64,
        page_size: usize,
        latency_probability: u8,
    ) -> Result<Option<Arc<SimulatorIO>>> {
        match SimulatorIO::new(
            seed,
            page_size,
            latency_probability,
            1,
            1,
            IoBackend::IoUring,
        ) {
            Ok(io) => Ok(Some(Arc::new(io))),
            Err(error) if io_uring_unavailable(&error) => {
                eprintln!("skipping io_uring case: host kernel does not support io_uring: {error}");
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn query_ids(conn: &Arc<Connection>) -> Result<Vec<i64>> {
        let mut ids = Vec::new();
        let mut stmt = conn.prepare("SELECT id FROM t ORDER BY id")?;
        stmt.run_with_row_callback(|row| {
            ids.push(row.get::<i64>(0).expect("id must be an integer"));
            Ok(())
        })?;
        Ok(ids)
    }

    #[derive(Debug, Default)]
    struct XorPageCodec {
        encodes: AtomicUsize,
        decodes: AtomicUsize,
    }

    impl PageCodec for XorPageCodec {
        fn codec_id(&self) -> PageCodecId {
            PageCodecId::new(*b"t16-xor-codec---")
        }

        fn required_reserved_bytes(&self) -> u8 {
            0
        }

        fn encode_page(
            &self,
            _context: PageCodecContext,
            input: &[u8],
            output: &mut [u8],
        ) -> turso_core::Result<()> {
            self.encodes.fetch_add(1, Ordering::Relaxed);
            output.copy_from_slice(input);
            for byte in output.iter_mut().skip(100) {
                *byte ^= 0xa5;
            }
            Ok(())
        }

        fn decode_page(
            &self,
            _context: PageCodecContext,
            input: &[u8],
            output: &mut [u8],
        ) -> turso_core::Result<()> {
            self.decodes.fetch_add(1, Ordering::Relaxed);
            output.copy_from_slice(input);
            for byte in output.iter_mut().skip(100) {
                *byte ^= 0xa5;
            }
            Ok(())
        }
    }

    #[test]
    fn multi_batch_commit_round_trips_page_codec_pages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("commit-page-codec.db");
        let db_path = db_path.to_str().expect("temporary path must be UTF-8");
        let wal_path = format!("{db_path}-wal");
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?);
        let codec = Arc::new(XorPageCodec::default());
        let codec_trait: Arc<dyn PageCodec> = codec.clone();
        let options = OpenOptions::new(Arc::new(SqliteDialect)).page_codec(codec_trait.clone());
        let db = Database::open(io.clone(), db_path, options)?;
        let writer = db.connect(
            ConnectOpts::new(SessionRole::Superuser).with_page_codec(codec_trait.clone()),
        )?;
        writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, payload BLOB)")?;
        let wal_file = io
            .files
            .borrow()
            .iter()
            .find(|file| file.path == wal_path)
            .cloned()
            .expect("WAL file must be open");
        let writes_before = wal_file.nr_pwrite_calls.get();

        writer.execute("BEGIN")?;
        writer.execute(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 2300) INSERT INTO t SELECT x, zeroblob(4000) FROM seq",
        )?;
        writer.execute("COMMIT")?;

        assert!(
            wal_file.nr_pwrite_calls.get() - writes_before >= 3,
            "the test transaction must span multiple WAL write batches"
        );
        assert!(codec.encodes.load(Ordering::Relaxed) > 0);
        assert_eq!(query_ids(&writer)?.len(), 2300);
        let mut integrity = String::new();
        writer
            .prepare("PRAGMA integrity_check")?
            .run_with_row_callback(|row| {
                integrity = row.get::<String>(0).expect("integrity result must be text");
                Ok(())
            })?;
        assert_eq!(integrity, "ok");
        drop(writer);
        drop(wal_file);
        drop(db);
        drop(io);

        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?);
        let db = Database::open(
            io,
            db_path,
            OpenOptions::new(Arc::new(SqliteDialect)).page_codec(codec_trait.clone()),
        )?;
        let reopened =
            db.connect(ConnectOpts::new(SessionRole::Superuser).with_page_codec(codec_trait))?;
        assert_eq!(query_ids(&reopened)?.len(), 2300);
        assert!(codec.decodes.load(Ordering::Relaxed) > 0);
        Ok(())
    }

    #[test]
    fn encrypted_multi_batch_commit_survives_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("commit-encrypted.db");
        let db_path = db_path.to_str().expect("temporary path must be UTF-8");
        let wal_path = format!("{db_path}-wal");
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?);
        let encryption = EncryptionOpts {
            cipher: "aegis256".into(),
            hexkey: "01".repeat(32),
        };
        let key = EncryptionKey::new_256([1; 32]);
        let options = || {
            OpenOptions::new(Arc::new(SqliteDialect))
                .db_opts(DatabaseOpts::new().with_encryption(true))
                .encryption(encryption.clone())
        };
        let connect_opts =
            || ConnectOpts::new(SessionRole::Superuser).with_encryption_key(Some(key.clone()));
        let db = Database::open(io.clone(), db_path, options())?;
        let writer = db.connect(connect_opts())?;
        writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, payload BLOB)")?;
        let wal_file = io
            .files
            .borrow()
            .iter()
            .find(|file| file.path == wal_path)
            .cloned()
            .expect("WAL file must be open");
        let writes_before = wal_file.nr_pwrite_calls.get();

        writer.execute("BEGIN")?;
        writer.execute(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 2300) INSERT INTO t SELECT x, zeroblob(4000) FROM seq",
        )?;
        writer.execute("COMMIT")?;

        assert!(
            wal_file.nr_pwrite_calls.get() - writes_before >= 3,
            "the encrypted transaction must span multiple WAL write batches"
        );
        assert_eq!(query_ids(&writer)?.len(), 2300);
        let mut integrity = String::new();
        writer
            .prepare("PRAGMA integrity_check")?
            .run_with_row_callback(|row| {
                integrity = row.get::<String>(0).expect("integrity result must be text");
                Ok(())
            })?;
        assert_eq!(integrity, "ok");
        drop(writer);
        drop(wal_file);
        drop(db);
        drop(io);

        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?);
        let db = Database::open(io, db_path, options())?;
        let reopened = db.connect(connect_opts())?;
        assert_eq!(query_ids(&reopened)?.len(), 2300);
        Ok(())
    }

    #[test]
    fn explicit_commit_immediate_pwritev_error_does_not_resurrect_rows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("commit-pwritev-error.db");
        let db_path = db_path.to_str().expect("temporary path must be UTF-8");
        let wal_path = format!("{db_path}-wal");
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?);
        let db = Database::open(
            io.clone(),
            db_path,
            OpenOptions::new(Arc::new(SqliteDialect)),
        )?;
        let writer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        let observer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;

        writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY)")?;
        writer.execute("BEGIN")?;
        writer.execute("INSERT INTO t VALUES(1)")?;

        let wal_file = io
            .files
            .borrow()
            .iter()
            .find(|file| file.path == wal_path)
            .cloned()
            .expect("WAL file must be open");
        let pwrite_faults_before = wal_file.nr_pwrite_faults.get();

        io.inject_fault_selective(&[(&wal_path, true)]);
        let commit_result = writer.execute("COMMIT");
        io.inject_fault_selective(&[(&wal_path, false)]);

        assert!(
            matches!(
                &commit_result,
                Err(LimboError::InternalError(message)) if message == FAULT_ERROR_MSG
            ),
            "expected the injected fault, got {commit_result:?}"
        );
        assert_eq!(
            wal_file.nr_pwrite_faults.get(),
            pwrite_faults_before + 1,
            "COMMIT must fail while submitting a WAL write"
        );
        assert!(
            writer.get_auto_commit(),
            "the failed COMMIT must end the explicit transaction"
        );
        assert_eq!(
            query_ids(&writer)?,
            Vec::<i64>::new(),
            "the writer must not retain changes from the rolled-back transaction"
        );
        assert_eq!(
            query_ids(&observer)?,
            Vec::<i64>::new(),
            "the rolled-back transaction must remain invisible to another connection"
        );

        writer.execute("BEGIN")?;
        writer.execute("INSERT INTO t VALUES(2)")?;
        writer.execute("COMMIT")?;

        assert_eq!(
            query_ids(&observer)?,
            vec![2],
            "a later transaction must not publish the failed row"
        );
        Ok(())
    }

    #[test]
    fn failed_second_wal_batch_rolls_back_and_allows_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("commit-second-batch-error.db");
        let db_path = db_path.to_str().expect("temporary path must be UTF-8");
        let wal_path = format!("{db_path}-wal");
        let Some(io) = io_uring_or_skip(1, 4096, 100)? else {
            return Ok(());
        };
        let db = Database::open(
            io.clone(),
            db_path,
            OpenOptions::new(Arc::new(SqliteDialect)),
        )?;
        let writer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        let observer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, payload BLOB)")?;

        let wal_file = io
            .files
            .borrow()
            .iter()
            .find(|file| file.path == wal_path)
            .cloned()
            .expect("WAL file must be open");
        writer.execute("BEGIN")?;
        writer.execute(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 2300) INSERT INTO t SELECT x, zeroblob(4000) FROM seq",
        )?;
        let wal_writes_before_update = wal_file.nr_pwrite_calls.get();
        writer.execute("UPDATE t SET id = id + 10000 WHERE id % 2 = 0")?;
        assert!(
            wal_file.nr_pwrite_calls.get() > wal_writes_before_update,
            "updating the rows after the oversized insert must revisit/spill WAL pages"
        );
        let faults_before = wal_file.nr_pwrite_faults.get();
        wal_file
            .partial_pwritev_completion_on_call
            .set(Some((wal_file.nr_pwrite_calls.get() + 2, 137)));
        let commit_result = writer.execute("COMMIT");
        wal_file.partial_pwritev_completion_on_call.set(None);

        assert!(
            commit_result.is_err(),
            "the second WAL batch must fail after a persisted byte prefix"
        );
        assert_eq!(
            wal_file.nr_pwrite_faults.get(),
            faults_before + 1,
            "the failpoint must fire exactly once on the scheduled second batch"
        );
        assert!(
            writer.get_auto_commit(),
            "failed COMMIT must roll back the transaction"
        );
        assert_eq!(query_ids(&writer)?, Vec::<i64>::new());
        assert_eq!(query_ids(&observer)?, Vec::<i64>::new());

        // Close and reopen after a byte-prefix write failed in the second batch.
        // This verifies recovery from the bytes visible through the file backend.
        drop(writer);
        drop(observer);
        drop(wal_file);
        drop(db);
        drop(io);
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::IoUring)?);
        let db = Database::open(io, db_path, OpenOptions::new(Arc::new(SqliteDialect)))?;
        let writer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        let observer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        assert_eq!(query_ids(&observer)?, Vec::<i64>::new());

        observer.execute("BEGIN")?;
        assert_eq!(query_ids(&observer)?, Vec::<i64>::new());
        writer.execute("BEGIN")?;
        writer.execute(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 2300) INSERT INTO t SELECT x, zeroblob(4000) FROM seq",
        )?;
        writer.execute("UPDATE t SET id = id + 10000 WHERE id % 2 = 0")?;
        writer.execute("COMMIT")?;
        writer.execute("PRAGMA wal_checkpoint(PASSIVE)")?;
        assert_eq!(query_ids(&observer)?, Vec::<i64>::new());
        observer.execute("ROLLBACK")?;

        let final_ids = query_ids(&observer)?;
        let sqlite_ref = rusqlite::Connection::open_in_memory()?;
        sqlite_ref.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, payload BLOB);             WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 2300)             INSERT INTO t SELECT x, zeroblob(4000) FROM seq;             UPDATE t SET id = id + 10000 WHERE id % 2 = 0;",
        )?;
        let mut sqlite_ids_stmt = sqlite_ref.prepare("SELECT id FROM t ORDER BY id")?;
        let expected_ids = sqlite_ids_stmt
            .query_map([], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(
            final_ids, expected_ids,
            "retry must preserve the exact row set"
        );
        let mut payload_stmt = observer.prepare(
            "SELECT count(*) FROM t WHERE length(payload) = 4000 AND payload = zeroblob(4000)",
        )?;
        let mut exact_payload_count = 0;
        payload_stmt.run_with_row_callback(|row| {
            exact_payload_count = row.get::<i64>(0).expect("payload count must be an integer");
            Ok(())
        })?;
        assert_eq!(
            exact_payload_count, 2300,
            "retry must preserve every payload byte"
        );
        let mut stmt = observer.prepare("SELECT count(*) FROM t")?;
        let mut count = 0;
        stmt.run_with_row_callback(|row| {
            count = row.get::<i64>(0).expect("count must be an integer");
            Ok(())
        })?;
        assert_eq!(count, 2300, "retry must commit every row exactly once");
        Ok(())
    }

    #[test]
    fn power_loss_cancels_pending_write_and_keeps_its_buffer_alive_until_release() -> Result<()> {
        use crate::runner::memory::io::MemorySimIO;
        use std::sync::Weak;
        use turso_core::{Buffer, Completion};

        let io = MemorySimIO::new(1, 4096, 0, 1, 1);
        let file = io.open_file("pending-write.wal", OpenFlags::Create, false)?;
        let buffer = Arc::new(Buffer::new(vec![0x5a; 4096]));
        let weak_buffer: Weak<Buffer> = Arc::downgrade(&buffer);
        let completion = Completion::new_write(|_| {});
        completion.keep_write_buffer_alive(buffer.clone());
        let _submitted =
            turso_core::File::pwritev(file.as_ref(), 0, vec![buffer.clone()], completion.clone())?;
        drop(buffer);

        assert!(weak_buffer.upgrade().is_some());
        io.power_loss()?;
        assert!(completion.finished());
        assert!(
            completion.failed(),
            "power loss must cancel the pending write"
        );
        assert!(
            weak_buffer.upgrade().is_some(),
            "the completion must retain its write buffer until its owner is dropped"
        );

        drop(completion);
        assert!(
            weak_buffer.upgrade().is_some(),
            "the returned I/O completion must also retain the buffer"
        );
        drop(_submitted);
        drop(file);
        assert!(
            weak_buffer.upgrade().is_none(),
            "the buffer must be released after the cancelled completion is dropped"
        );
        Ok(())
    }

    #[test]
    fn power_loss_after_partial_wal_batch_recovers_only_durable_rows() -> Result<()> {
        // 17k 4-KiB payload rows force more than sixteen WAL batches.
        // Sample the first, middle, penultimate, and final write batches.
        for (failed_batch, prefix_bytes) in [
            (1, 4120),
            (8, 4120),
            (16, 4120),
            (17, usize::MAX), // every byte, including the final commit frame, before completion
        ] {
            use crate::runner::memory::io::MemorySimIO;

            let dir = tempfile::tempdir()?;
            let db_path = dir.path().join("commit-prefix-crash.db");
            let db_path = db_path.to_str().expect("temporary path must be UTF-8");
            let wal_path = format!("{db_path}-wal");
            let io = Arc::new(MemorySimIO::new(1, 4096, 0, 1, 1));
            let db = Database::open(
                io.clone(),
                db_path,
                OpenOptions::new(Arc::new(SqliteDialect)),
            )?;
            let writer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
            writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, payload BLOB)")?;
            writer.execute("INSERT INTO t VALUES (0, zeroblob(4000))")?;

            let wal_file = io
                .files
                .borrow()
                .get(&wal_path)
                .cloned()
                .expect("WAL file must be open");
            writer.execute("BEGIN")?;
            writer.execute(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 17000) INSERT INTO t SELECT x, zeroblob(4000) FROM seq",
        )?;
            writer.execute("UPDATE t SET id = id + 20000 WHERE id % 2 = 0")?;
            wal_file.fail_pwritev_with_prefix_after(failed_batch, prefix_bytes);

            assert!(
                writer.execute("COMMIT").is_err(),
                "selected WAL batch must fail after persisting its prefix"
            );
            assert_eq!(
                wal_file.partial_pwritev_fault_count(),
                1,
                "the partial write failure must fire exactly once"
            );

            // Restore the image captured by the I/O callback itself, before
            // COMMIT can roll back or release any state after the error.
            let crash_image = wal_file
                .take_crash_image()
                .expect("the partial-write callback must capture a crash image");
            wal_file.restore_crash_image(crash_image);
            io.power_loss()?;
            io.persist_files()?;
            drop(writer);
            drop(wal_file);
            drop(db);

            // The two engines recover independent copies of the same
            // point-in-time crash image.
            let turso_dir = tempfile::tempdir()?;
            let sqlite_dir = tempfile::tempdir()?;
            let turso_path = turso_dir.path().join("crash.db");
            let sqlite_path = sqlite_dir.path().join("crash.db");
            std::fs::copy(db_path, &turso_path)?;
            std::fs::copy(
                format!("{db_path}-wal"),
                format!("{}-wal", turso_path.display()),
            )?;
            std::fs::copy(db_path, &sqlite_path)?;
            std::fs::copy(
                format!("{db_path}-wal"),
                format!("{}-wal", sqlite_path.display()),
            )?;
            let turso_path = turso_path.to_str().expect("temporary path must be UTF-8");
            let sqlite_path = sqlite_path.to_str().expect("temporary path must be UTF-8");
            let recovered = Database::open(
                Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?),
                turso_path,
                OpenOptions::new(Arc::new(SqliteDialect)),
            )?;
            let reader = recovered.connect(ConnectOpts::new(SessionRole::Superuser))?;
            assert_eq!(
                query_ids(&reader)?,
                vec![0],
                "previous commits must survive and the failed transaction must remain atomic"
            );
            let mut stmt = reader.prepare("PRAGMA integrity_check")?;
            let mut integrity = String::new();
            stmt.run_with_row_callback(|row| {
                integrity = row.get::<String>(0).expect("integrity result must be text");
                Ok(())
            })?;
            assert_eq!(integrity, "ok");
            let sqlite = rusqlite::Connection::open(sqlite_path)?;
            let sqlite_integrity: String =
                sqlite.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
            let sqlite_rows: i64 =
                sqlite.query_row("SELECT count(*) FROM t", [], |row| row.get(0))?;
            assert_eq!(sqlite_integrity, "ok");
            assert_eq!(
                sqlite_rows, 1,
                "SQLite must preserve the prior commit without exposing the failed transaction"
            );
        }
        Ok(())
    }

    #[test]
    fn third_wal_batch_failure_leaves_the_first_two_batches_uncommitted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("commit-third-batch-error.db");
        let db_path = db_path.to_str().expect("temporary path must be UTF-8");
        let wal_path = format!("{db_path}-wal");
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?);
        let db = Database::open(
            io.clone(),
            db_path,
            OpenOptions::new(Arc::new(SqliteDialect)),
        )?;
        let writer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        let observer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, payload BLOB)")?;
        let wal_file = io
            .files
            .borrow()
            .iter()
            .find(|file| file.path == wal_path)
            .cloned()
            .expect("WAL file must be open");

        writer.execute("BEGIN")?;
        writer.execute(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 2300) INSERT INTO t SELECT x, zeroblob(4000) FROM seq",
        )?;
        wal_file
            .fail_pwritev_completion_on_call
            .set(Some(wal_file.nr_pwrite_calls.get() + 3));
        let commit_result = writer.execute("COMMIT");
        wal_file.fail_pwritev_completion_on_call.set(None);

        assert!(commit_result.is_err(), "third WAL batch must fail");
        assert_eq!(
            wal_file.nr_pwrite_faults.get(),
            1,
            "the failpoint must fire on the scheduled third batch"
        );
        assert_eq!(query_ids(&observer)?, Vec::<i64>::new());

        drop(writer);
        drop(observer);
        drop(wal_file);
        drop(db);
        drop(io);
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?);
        let db = Database::open(io, db_path, OpenOptions::new(Arc::new(SqliteDialect)))?;
        let observer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        assert_eq!(query_ids(&observer)?, Vec::<i64>::new());
        Ok(())
    }

    #[test]
    fn savepoint_rollback_after_multi_batch_spill_commits_only_later_rows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("commit-savepoint-spill.db");
        let db_path = db_path.to_str().expect("temporary path must be UTF-8");
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?);
        let db = Database::open(io, db_path, OpenOptions::new(Arc::new(SqliteDialect)))?;
        let writer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, payload BLOB)")?;
        writer.execute("BEGIN")?;
        writer.execute("SAVEPOINT before_bulk")?;
        writer.execute(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 2300) INSERT INTO t SELECT x, zeroblob(4000) FROM seq",
        )?;
        writer.execute("ROLLBACK TO before_bulk")?;
        writer.execute("RELEASE before_bulk")?;
        writer.execute("INSERT INTO t VALUES(7, zeroblob(100))")?;
        writer.execute("COMMIT")?;

        assert_eq!(query_ids(&writer)?, vec![7]);
        let mut stmt = writer.prepare("PRAGMA integrity_check")?;
        let mut integrity = String::new();
        stmt.run_with_row_callback(|row| {
            integrity = row.get::<String>(0).expect("integrity result must be text");
            Ok(())
        })?;
        assert_eq!(integrity, "ok");
        Ok(())
    }

    #[test]
    fn failed_spilled_page_read_during_commit_rolls_back_and_allows_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("commit-spilled-read-error.db");
        let db_path = db_path.to_str().expect("temporary path must be UTF-8");
        let wal_path = format!("{db_path}-wal");
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?);
        let db = Database::open(
            io.clone(),
            db_path,
            OpenOptions::new(Arc::new(SqliteDialect)),
        )?;
        let writer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        let observer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, payload BLOB)")?;
        let wal_file = io
            .files
            .borrow()
            .iter()
            .find(|file| file.path == wal_path)
            .cloned()
            .expect("WAL file must be open");

        writer.execute("BEGIN")?;
        writer.execute(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 2300) INSERT INTO t SELECT x, zeroblob(4000) FROM seq",
        )?;
        let pread_faults_before = wal_file.nr_pread_faults.get();
        io.inject_fault_selective(&[(&wal_path, true)]);
        let commit_result = writer.execute("COMMIT");
        io.inject_fault_selective(&[(&wal_path, false)]);

        assert!(
            commit_result.is_err(),
            "spilled-page WAL reread must fail COMMIT"
        );
        assert_eq!(
            wal_file.nr_pread_faults.get(),
            pread_faults_before + 1,
            "commit must reach the injected WAL read"
        );
        assert_eq!(query_ids(&writer)?, Vec::<i64>::new());
        assert_eq!(query_ids(&observer)?, Vec::<i64>::new());

        writer.execute("BEGIN")?;
        writer.execute("INSERT INTO t VALUES(99999, zeroblob(100))")?;
        writer.execute("COMMIT")?;
        assert_eq!(query_ids(&observer)?, vec![99999]);
        Ok(())
    }

    #[test]
    fn failed_wal_sync_rolls_back_and_allows_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("commit-sync-error.db");
        let db_path = db_path.to_str().expect("temporary path must be UTF-8");
        let wal_path = format!("{db_path}-wal");
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?);
        let db = Database::open(
            io.clone(),
            db_path,
            OpenOptions::new(Arc::new(SqliteDialect)),
        )?;
        let writer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        let observer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        writer.execute("PRAGMA data_sync_retry=ON")?;
        writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY)")?;

        let wal_file = io
            .files
            .borrow()
            .iter()
            .find(|file| file.path == wal_path)
            .cloned()
            .expect("WAL file must be open");
        let sync_faults_before = wal_file.nr_sync_faults.get();
        wal_file
            .fail_sync_completion_on_call
            .set(Some(wal_file.nr_sync_calls.get() + 1));

        writer.execute("BEGIN")?;
        writer.execute("INSERT INTO t VALUES(1)")?;
        let commit_result = writer.execute("COMMIT");
        wal_file.fail_sync_completion_on_call.set(None);

        assert!(
            commit_result.is_err(),
            "injected WAL fsync failure must fail COMMIT"
        );
        assert_eq!(
            wal_file.nr_sync_faults.get(),
            sync_faults_before + 1,
            "the fsync failpoint must fire exactly once"
        );
        assert_eq!(query_ids(&writer)?, Vec::<i64>::new());
        assert_eq!(query_ids(&observer)?, Vec::<i64>::new());

        writer.execute("BEGIN")?;
        writer.execute("INSERT INTO t VALUES(2)")?;
        writer.execute("COMMIT")?;
        assert_eq!(query_ids(&observer)?, vec![2]);
        Ok(())
    }

    /// What this test checks: the default backend reports a sync as in
    /// progress only until the sync finishes. `execute_faulty_query` injects
    /// no faults while a sync is in progress, so a sync that stays in
    /// progress turns off fault injection for the rest of the run.
    #[test]
    fn finished_sync_is_not_in_progress() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("finished-sync.db");
        let path = path.to_str().expect("temporary path must be UTF-8");
        let io = SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?;
        let file = io.open_file(path, OpenFlags::Create, false)?;

        let sync = file.sync(Completion::new_sync(|_| {}), FileSyncType::Fsync)?;
        while !sync.finished() {
            io.step()?;
        }

        assert!(sync.succeeded(), "the sync must succeed");
        assert!(
            !io.syncing(),
            "a finished sync must not count as a sync in progress"
        );
        Ok(())
    }
}
