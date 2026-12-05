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
            fail_sync_completion_on_call: Cell::new(None),
            nr_pread_calls: Cell::new(0),
            nr_pwrite_calls: Cell::new(0),
            nr_sync_calls: Cell::new(0),
            page_size: self.page_size,
            rng: RefCell::new(ChaCha8Rng::seed_from_u64(self.seed)),
            latency_probability: self.latency_probability,
            sync_completion: RefCell::new(None),
            #[cfg(test)]
            capture_next_pwritev: Cell::new(false),
            #[cfg(test)]
            capture_commit_marker_pwritev: Cell::new(false),
            #[cfg(test)]
            captured_pwritev: RefCell::new(None),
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
    use std::time::{Duration, Instant};
    use turso_core::SessionRole;

    use anyhow::Result;
    use rusqlite::Connection as SqliteConnection;
    use turso_core::io::FileSyncType;
    use turso_core::{
        Completion, ConnectOpts, Connection, Database, DatabaseOpts, EncryptionKey, EncryptionOpts,
        IO, LimboError, OpenFlags, OpenOptions, PageCodec, PageCodecContext, PageCodecId,
        StepResult,
    };
    use turso_sqlite::SqliteDialect;

    use super::SimulatorIO;
    use crate::runner::{FAULT_ERROR_MSG, SimIO, cli::IoBackend};

    fn query_ids(conn: &Arc<Connection>) -> Result<Vec<i64>> {
        let mut ids = Vec::new();
        let mut stmt = conn.prepare("SELECT id FROM t ORDER BY id")?;
        stmt.run_with_row_callback(|row| {
            ids.push(row.get::<i64>(0).expect("id must be an integer"));
            Ok(())
        })?;
        Ok(ids)
    }

    fn query_sqlite_ids(path: &std::path::Path) -> Result<Vec<i64>> {
        let conn = SqliteConnection::open(path)?;
        let mut stmt = conn.prepare("SELECT id FROM t ORDER BY id")?;
        let ids = stmt
            .query_map([], |row| row.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let integrity: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        anyhow::ensure!(integrity == "ok", "SQLite integrity_check: {integrity}");
        Ok(ids)
    }

    fn assert_atomic_rows(ids: &[i64]) -> Result<()> {
        anyhow::ensure!(ids.first() == Some(&0), "previous committed row is missing");
        anyhow::ensure!(
            ids.len() == 1 || ids.iter().copied().eq(0..=5000),
            "crash recovery exposed a partially applied transaction: rows={}",
            ids.len()
        );
        Ok(())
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
        let wal_writes_before_update = wal_file.nr_pwrite_calls.get();
        writer.execute("UPDATE t SET id = id + 10000 WHERE id % 2 = 0")?;
        assert!(
            wal_file.nr_pwrite_calls.get() > wal_writes_before_update,
            "updating the rows after the oversized insert must revisit/spill WAL pages"
        );
        wal_file
            .fail_pwritev_completion_on_call
            .set(Some(wal_file.nr_pwrite_calls.get() + 2));
        let commit_result = writer.execute("COMMIT");
        wal_file.fail_pwritev_completion_on_call.set(None);

        assert!(commit_result.is_err(), "the second WAL batch must fail");
        assert!(
            writer.get_auto_commit(),
            "failed COMMIT must roll back the transaction"
        );
        assert_eq!(query_ids(&writer)?, Vec::<i64>::new());
        assert_eq!(query_ids(&observer)?, Vec::<i64>::new());

        // Drop the database immediately after a completed early batch and a
        // failed later batch. Reopen from the bytes that reached the files.
        drop(writer);
        drop(observer);
        drop(wal_file);
        drop(db);
        drop(io);
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::Default)?);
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
        assert_eq!(query_ids(&observer)?, Vec::<i64>::new());
        observer.execute("ROLLBACK")?;

        let final_ids = query_ids(&observer)?;
        assert_eq!(final_ids.len(), 2300);
        assert_eq!(final_ids.first(), Some(&1));
        assert_eq!(final_ids.last(), Some(&12300));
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
        assert_eq!(query_ids(&writer)?, Vec::<i64>::new());
        assert_eq!(query_ids(&observer)?, Vec::<i64>::new());

        writer.execute("BEGIN")?;
        writer.execute("INSERT INTO t VALUES(2)")?;
        writer.execute("COMMIT")?;
        assert_eq!(query_ids(&observer)?, vec![2]);
        Ok(())
    }

    #[test]
    #[ignore = "requires a Linux host with usable io_uring; run explicitly on a capable runner"]
    fn active_wal_commit_late_io_uring_cqe_keeps_abort_and_releases_payload() -> Result<()> {
        // Keep this out of portable default suites. Explicit runs on a
        // designated io_uring runner must fail if backend setup is unavailable.
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::IoUring)?);
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("active-wal-late-cqe.db");
        let db_path = db_path.to_str().expect("temporary path must be UTF-8");
        let db = Database::open(
            io.clone(),
            db_path,
            OpenOptions::new(Arc::new(SqliteDialect)),
        )?;
        let writer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        let observer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, payload BLOB)")?;
        writer.execute("INSERT INTO t VALUES(0, zeroblob(16))")?;
        writer.execute("BEGIN")?;
        writer.execute(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 5000) INSERT INTO t SELECT x, zeroblob(4000) FROM seq",
        )?;

        let wal_file = io
            .files
            .borrow()
            .iter()
            .find(|file| file.path.ends_with("-wal"))
            .expect("WAL file must be open")
            .clone();
        let prior_wal_size = wal_file.inner.size()?;
        wal_file.arm_pwritev_capture();
        let mut commit = writer.prepare("COMMIT")?;
        let captured = loop {
            match commit.step()? {
                StepResult::IO => {
                    if let Some(captured) = wal_file.take_captured_pwritev() {
                        break captured;
                    }
                    io.step()?;
                }
                StepResult::Done => panic!("COMMIT finished before the WAL write was observed"),
                StepResult::Row => panic!("COMMIT unexpectedly returned a row"),
                other => panic!("unexpected COMMIT step result: {other:?}"),
            }
        };
        assert!(!captured.buffers.is_empty());
        assert!(captured.expected_end > prior_wal_size);
        let deadline = Instant::now() + Duration::from_secs(5);
        while wal_file.inner.size()? < captured.expected_end {
            assert!(Instant::now() < deadline, "kernel WAL write did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }

        // The WAL bytes have reached the file, but the userspace CQ drain has
        // not run. Cancellation must win even when the successful write CQE
        // is already queued in the real kernel ring.
        io.inner
            .cancel(std::slice::from_ref(&captured.completion))?;
        assert_eq!(
            captured.completion.get_error(),
            Some(turso_core::CompletionError::Aborted)
        );
        assert!(
            captured
                .buffers
                .iter()
                .any(|buffer| buffer.upgrade().is_some())
        );
        io.inner.step()?;
        assert_eq!(
            captured.completion.get_error(),
            Some(turso_core::CompletionError::Aborted),
            "late successful CQE must not overwrite cancellation"
        );
        let commit_error = commit
            .step()
            .expect_err("cancelled active WAL COMMIT must fail");
        assert!(
            format!("{commit_error:?}").contains("Aborted"),
            "expected cancellation error, got {commit_error:?}"
        );
        assert!(writer.get_auto_commit());
        assert_eq!(query_ids(&writer)?, vec![0]);
        assert_eq!(query_ids(&observer)?, vec![0]);
        drop(captured.completion);
        assert!(
            captured
                .buffers
                .iter()
                .all(|buffer| buffer.upgrade().is_none()),
            "WAL payloads should be released after CQ drain and owner cleanup"
        );

        writer.execute("BEGIN")?;
        writer.execute("INSERT INTO t VALUES(50001, zeroblob(16))")?;
        writer.execute("COMMIT")?;
        assert_eq!(query_ids(&observer)?, vec![0, 50001]);
        drop(commit);
        drop(writer);
        drop(observer);
        drop(db);
        io.close_files();
        let db = Database::open(io, db_path, OpenOptions::new(Arc::new(SqliteDialect)))?;
        let reopened = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        assert_eq!(query_ids(&reopened)?, vec![0, 50001]);
        Ok(())
    }

    #[test]
    #[ignore = "requires Linux io_uring; run explicitly to test recovery after the final WAL commit frame"]
    fn crash_image_after_last_commit_frame_recovers_atomically_in_turso_and_sqlite() -> Result<()> {
        // This is a process-crash image: the full final frame write is in the
        // kernel page cache, but the commit's fsync has not run. After copying
        // the files, the outcome may be old or new; partial visibility is never
        // valid. Power-loss durability is tested separately by fsync gates.
        let io = Arc::new(SimulatorIO::new(1, 4096, 0, 1, 1, IoBackend::IoUring)?);
        let dir = tempfile::tempdir()?;
        let db_path = dir.path().join("last-commit-frame.db");
        let db_path_str = db_path.to_str().expect("temporary path must be UTF-8");
        let wal_path = std::path::PathBuf::from(format!("{db_path_str}-wal"));
        let db = Database::open(
            io.clone(),
            db_path_str,
            OpenOptions::new(Arc::new(SqliteDialect)),
        )?;
        let writer = db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        writer.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, payload BLOB)")?;
        writer.execute("INSERT INTO t VALUES(0, zeroblob(16))")?;
        writer.execute("BEGIN")?;
        writer.execute(
            "WITH RECURSIVE seq(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM seq WHERE x < 5000) INSERT INTO t SELECT x, zeroblob(4000) FROM seq",
        )?;

        let wal_file = io
            .files
            .borrow()
            .iter()
            .find(|file| file.path.ends_with("-wal"))
            .expect("WAL file must be open")
            .clone();
        wal_file.arm_commit_marker_pwritev_capture();
        let mut commit = writer.prepare("COMMIT")?;
        let captured = loop {
            match commit.step()? {
                StepResult::IO => {
                    if let Some(captured) = wal_file.take_captured_pwritev() {
                        break captured;
                    }
                    io.step()?;
                }
                StepResult::Done => {
                    panic!("COMMIT finished before the final WAL frame was captured")
                }
                StepResult::Row => panic!("COMMIT unexpectedly returned a row"),
                other => panic!("unexpected COMMIT step result: {other:?}"),
            }
        };
        assert!(
            captured.buffers.iter().any(|buffer| {
                buffer.upgrade().is_some_and(|buffer| {
                    u32::from_be_bytes(buffer.as_slice()[4..8].try_into().unwrap()) != 0
                })
            }),
            "captured pwritev must contain the final WAL frame's nonzero db_size commit marker"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while wal_file.inner.size()? < captured.expected_end {
            assert!(
                Instant::now() < deadline,
                "final WAL frame was not fully written"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !captured.completion.finished(),
            "capture must precede userspace completion handling"
        );

        // Materialize two independent crash images before cancellation,
        // rollback, file close, or any other cleanup can alter the source.
        let turso_image = dir.path().join("turso-crash.db");
        let sqlite_image = dir.path().join("sqlite-crash.db");
        for image in [&turso_image, &sqlite_image] {
            std::fs::copy(&db_path, image)?;
            std::fs::copy(&wal_path, format!("{}-wal", image.display()))?;
        }

        // Drop the live, in-flight original only after both immutable copies
        // exist. Recovery is performed independently on each copy.
        drop(captured);
        drop(commit);
        drop(writer);
        drop(db);
        io.close_files();

        let recovery_io = Arc::new(SimulatorIO::new(3, 4096, 0, 1, 1, IoBackend::Default)?);
        let recovered_db = Database::open(
            recovery_io,
            turso_image.to_str().unwrap(),
            OpenOptions::new(Arc::new(SqliteDialect)),
        )?;
        let recovered = recovered_db.connect(ConnectOpts::new(SessionRole::Superuser))?;
        let turso_rows = query_ids(&recovered)?;
        assert_atomic_rows(&turso_rows)?;
        let mut integrity = String::new();
        recovered
            .prepare("PRAGMA integrity_check")?
            .run_with_row_callback(|row| {
                integrity = row.get::<String>(0).expect("integrity result must be text");
                Ok(())
            })?;
        assert_eq!(integrity, "ok");

        let sqlite_rows = query_sqlite_ids(&sqlite_image)?;
        assert_atomic_rows(&sqlite_rows)?;
        assert_eq!(
            turso_rows, sqlite_rows,
            "independent Turso and SQLite recovery must expose the same whole transaction state"
        );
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
