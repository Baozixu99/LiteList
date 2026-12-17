//! One writer per data directory. Only rotate a validated previous snapshot.
use crate::model::{Document, SCHEMA_VERSION};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    ptr::null,
    sync::atomic::{AtomicU64, Ordering},
};
use windows_sys::Win32::{
    Foundation::ERROR_UNABLE_TO_MOVE_REPLACEMENT_2,
    Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW, ReplaceFileW},
};

const LIMIT: usize = 32 * 1024 * 1024;
const TOO_LARGE: &str = "数据文件超过 32 MiB 上限";
const MAIN: &str = "state.json";
const BACKUP: &str = "state.backup.json";
const PRE_V5: &str = "state.pre-v5.json";

pub fn data_dir() -> Result<PathBuf, String> {
    let mut args = std::env::args_os().skip(1);
    let custom = if args.any(|a| a == "--data-dir") {
        let arg = args
            .next()
            .filter(|p| !p.is_empty() && !p.to_string_lossy().starts_with("--"))
            .ok_or("--data-dir 缺少目录参数")?;
        Some(PathBuf::from(arg))
    } else {
        None
    };
    litelist::client::data_dir(custom)
}

/// The handle, not the existence of the file, owns the lock. This also covers
/// aliases of the same directory and instances running in other login sessions.
pub fn lock_directory(dir: &Path) -> Result<File, String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(dir.join(".litelist.lock"))
        .map_err(|e| {
            format!(
                "无法独占数据目录，请检查写入权限或关闭其他实例。\n{}\n{e}",
                dir.display()
            )
        })
}

/// Only NotFound is treated as absent. Never try backup recovery on an
/// inaccessible or oversized file, which may still contain a valid document.
fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}：{e}", path.display())),
    };
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    if len > LIMIT as u64 {
        return Err(TOO_LARGE.into());
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > LIMIT {
        return Err(TOO_LARGE.into());
    }
    Ok(Some(bytes))
}

// Keep the on-disk version separate from the normalized in-memory document.
fn parse(bytes: &[u8]) -> Result<(Document, u32), String> {
    let mut doc: Document = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let version = doc.version;
    doc.validate()?;
    Ok((doc, version))
}

pub fn read_document(path: &Path) -> Result<Document, String> {
    Ok(parse(&read_bytes(path)?.ok_or("找不到数据文件")?)?.0)
}

#[cfg(test)]
pub fn load(dir: &Path) -> Result<(Document, Option<String>), String> {
    let (doc, notice, _) = open_profile(dir)?;
    Ok((doc, notice))
}

#[derive(Default)]
pub struct Baseline {
    digest: Option<String>,
    version: u32,
    // A file read at startup may contain different whitespace or default fields.
    encoded_here: bool,
}
fn checksum(bytes: &[u8]) -> Result<String, String> {
    crate::agent::digest(bytes).map_err(|_| "无法计算数据文件摘要".into())
}
pub fn open_profile(dir: &Path) -> Result<(Document, Option<String>, Baseline), String> {
    let main = dir.join(MAIN);
    let backup = dir.join(BACKUP);
    let Some(bytes) = read_bytes(&main)? else {
        return match read_bytes(&backup)? {
            None => Ok((Document::default(), None, Baseline::default())),
            Some(bytes) => Ok((
                parse(&bytes)?.0,
                Some("主数据缺失，已从备份恢复。".into()),
                Baseline::default(),
            )),
        };
    };
    let error = match parse(&bytes) {
        Ok((doc, version)) => {
            return Ok((
                doc,
                None,
                Baseline {
                    digest: Some(checksum(&bytes)?),
                    version,
                    encoded_here: false,
                },
            ));
        }
        Err(error) => error,
    };
    // A future schema may have no other recognizable fields.
    #[derive(serde::Deserialize)]
    struct Header {
        version: u64,
    }
    if let Ok(header) = serde_json::from_slice::<Header>(&bytes)
        && header.version > u64::from(SCHEMA_VERSION)
    {
        return Err(format!("数据版本 {} 过新，请升级 LiteList", header.version));
    }
    let doc = read_document(&backup).map_err(|backup_error| {
        format!(
            "数据及备份无法读取，已停止启动以保护原文件。\n{}\n{error}\n{backup_error}",
            dir.display()
        )
    })?;
    let corrupt = dir.join(format!("state.corrupt-{}.json", crate::model::now()));
    move_new(&main, &corrupt).map_err(|e| e.to_string())?;
    Ok((
        doc,
        Some("主数据异常，已从备份恢复。原文件已保留。".into()),
        Baseline::default(),
    ))
}

// Bound the serialized length too. Otherwise a successful save can leave a
// file that the next launch cannot read, e.g. after adding many large notes.
#[derive(Default)]
struct Snapshot(Vec<u8>);

impl Write for Snapshot {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > LIMIT - self.0.len() {
            return Err(io::Error::other(TOO_LARGE));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode(doc: &Document) -> Result<Vec<u8>, String> {
    doc.validate_for_save()?;
    let mut bytes = Snapshot::default();
    serde_json::to_writer(&mut bytes, doc).map_err(|e| e.to_string())?;
    Ok(bytes.0)
}

pub fn write_document(path: &Path, doc: &Document) -> Result<(), String> {
    atomic_write(path, &encode(doc)?)
}

// The rotating backup will be displaced on the next save. Keep a separate
// byte-for-byte copy of the old schema, including any unknown legacy fields.
fn preserve_legacy(dir: &Path, bytes: &[u8], version: u32) -> Result<(), String> {
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    let backup = dir.join(PRE_V5);
    match read_bytes(&backup)? {
        None => atomic_write(&backup, bytes),
        // A failed ReplaceFileW can leave the completed migration backup.
        Some(existing) if existing == bytes => Ok(()),
        Some(_) => Err(format!(
            "已有不同的升级前备份，请先移至其他位置再重试。\n{}",
            backup.display()
        )),
    }
}

#[cfg(test)]
fn save(dir: &Path, doc: &Document) -> Result<(), String> {
    let mut baseline = Baseline::default();
    if let Some(bytes) = read_bytes(&dir.join(MAIN))? {
        let version = parse(&bytes)?.1;
        baseline = Baseline {
            digest: Some(checksum(&bytes)?),
            version,
            encoded_here: false,
        };
    }
    baseline.save_snapshot(dir, &mut doc.clone())
}

impl Baseline {
    // The directory lock excludes LiteList instances, but an editor or sync tool
    // can still replace state.json. Check the original bytes before every commit.
    pub fn save_snapshot(&mut self, dir: &Path, doc: &mut Document) -> Result<(), String> {
        let main = dir.join(MAIN);
        let Some(bytes) = read_bytes(&main)? else {
            if self.digest.is_some() {
                return Err("运行期间主数据文件被移走，请先导出当前清单并检查原件".into());
            }
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            let encoded = encode(doc)?;
            // Recovery may have loaded an older document from the rotating backup.
            if let Some(backup) = read_bytes(&dir.join(BACKUP))? {
                let (_, version) = parse(&backup)?;
                preserve_legacy(dir, &backup, version)?;
            }
            let digest = checksum(&encoded)?;
            atomic_write(&main, &encoded)?;
            self.digest = Some(digest);
            self.version = SCHEMA_VERSION;
            self.encoded_here = true;
            return Ok(());
        };
        if self.digest.as_ref() != Some(&checksum(&bytes)?) {
            return Err("主数据文件已被其他程序修改，已停止覆盖。请先导出当前清单并保留外部文件，恢复启动时或最近一次保存的原件后重试。".into());
        }
        // An exact match with a validated snapshot needs no second parse unless
        // the journal must compare the old and new task fields.
        let events = !doc.events.disabled();
        if events {
            let (previous, _) = parse(&bytes)?;
            crate::events::Journal::prepare(doc, Some(&previous));
            if self.version == SCHEMA_VERSION && &previous == doc {
                return Ok(());
            }
        }
        let encoded = encode(doc)?;
        if encoded == bytes {
            self.encoded_here = true;
            return Ok(());
        }
        if !events
            && !self.encoded_here
            && self.version == SCHEMA_VERSION
            && parse(&bytes)?.0 == *doc
        {
            // An unchanged exit must not evict the last useful backup.
            return Ok(());
        }
        let digest = checksum(&encoded)?;
        preserve_legacy(dir, &bytes, self.version)?;
        commit(&main, &encoded, Some((&dir.join(BACKUP), &bytes)))?;
        self.digest = Some(digest);
        self.version = SCHEMA_VERSION;
        self.encoded_here = true;
        Ok(())
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn move_new(src: &Path, dst: &Path) -> io::Result<()> {
    // SAFETY: both paths are NUL-terminated and live for this call.
    if unsafe {
        MoveFileExW(
            wide(src).as_ptr(),
            wide(dst).as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn replace(temp: &Path, main: &Path, backup: &Path) -> io::Result<()> {
    // ReplaceFileW moves the original to backup without writing or flushing
    // a second copy. REPLACEFILE_WRITE_THROUGH is unsupported; sync temp first.
    // SAFETY: all paths are NUL-terminated and live for this call.
    if unsafe {
        ReplaceFileW(
            wide(main).as_ptr(),
            wide(temp).as_ptr(),
            wide(backup).as_ptr(),
            0,
            null(),
            null(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn create_temp(path: &Path) -> io::Result<(PathBuf, File)> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("{}-{n}.tmp", std::process::id()));
        match File::create_new(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// New snapshots and exports must never overwrite a name that already exists.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    commit(path, bytes, None)
}

// sync_all can take seconds. Recheck the target after that wait, immediately
// before replacement. Bound the second read even if the file has grown.
fn verify_original(path: &Path, mut original: &[u8]) -> io::Result<()> {
    let mut file = File::open(path)?;
    let mut buf = [0; 16 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 && original.is_empty() {
            return Ok(());
        }
        if n == 0 || !original.starts_with(&buf[..n]) {
            return Err(io::Error::other(
                "写入期间主数据已被修改，已停止覆盖。请先导出当前清单。",
            ));
        }
        original = &original[n..];
    }
}

fn commit(path: &Path, bytes: &[u8], backup: Option<(&Path, &[u8])>) -> Result<(), String> {
    let (temp, mut file) = create_temp(path).map_err(|e| e.to_string())?;
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|_| match backup {
        Some((backup, original)) => {
            verify_original(path, original).and_then(|_| replace(&temp, path, backup))
        }
        None => move_new(&temp, path),
    });
    if let Err(e) = result {
        // In this partial failure Windows has already moved the original to
        // backup. load() can recover it. Retain the new snapshot for recovery.
        if e.raw_os_error() == Some(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2 as i32) {
            return Err(format!(
                "替换失败，旧数据在备份中，新数据已保留在 {}\n{e}",
                temp.display()
            ));
        }
        let _ = fs::remove_file(&temp);
        return Err(format!("无法保存 {}：{e}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Deref;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            static ID: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "LiteList-测试-{}-{}-{}",
                std::process::id(),
                crate::model::now(),
                ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            Dir(dir)
        }
        fn seed() -> Self {
            let dir = Self::new();
            save(&dir, &snapshot(1)).unwrap();
            save(&dir, &snapshot(2)).unwrap();
            dir
        }
    }
    impl Deref for Dir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn snapshot(id: u64) -> Document {
        Document {
            next_id: id,
            ..Default::default()
        }
    }

    #[test]
    #[ignore = "measure real file replacement on an isolated volume"]
    fn save_snapshot_microbenchmark() {
        use crate::{events::Journal, model::Model};
        use std::time::Instant;
        for enabled in [false, true] {
            let dir = Dir::new();
            let mut baseline = Baseline::default();
            let mut model = Model::new(Document::default());
            if enabled {
                model.doc.events = Journal::fresh();
            }
            assert_eq!(model.add(&"测量保存\n".repeat(10_000)), 10_000);
            baseline.save_snapshot(&dir, &mut model.doc).unwrap();
            let mut times = Vec::new();
            for _ in 0..7 {
                model.toggle(5000);
                let mut doc = model.doc.clone();
                let start = Instant::now();
                baseline.save_snapshot(&dir, &mut doc).unwrap();
                times.push(start.elapsed().as_micros());
            }
            times.sort_unstable();
            eprintln!(
                "10k tasks, one toggle, real save with sync and replace, events {enabled}: median {} us, max {} us",
                times[3], times[6]
            );
            let saved = read_document(&dir.join(MAIN)).unwrap();
            assert_eq!(saved.tasks, model.doc.tasks);
            let previous = read_document(&dir.join(BACKUP)).unwrap();
            assert!(previous.tasks[4999].completed_at.is_none());
        }
    }

    #[test]
    fn unexpected_edits_and_deletion_leave_the_external_file_and_backup_alone() {
        let dir = Dir::seed();
        let main = dir.join(MAIN);
        let original = fs::read(&main).unwrap();
        let (mut doc, _, mut baseline) = open_profile(&dir).unwrap();
        doc.next_id = 3;
        let external = encode(&snapshot(90)).unwrap();
        fs::write(&main, &external).unwrap();
        assert!(baseline.save_snapshot(&dir, &mut doc).is_err());
        assert_eq!(fs::read(&main).unwrap(), external);
        fs::remove_file(&main).unwrap();
        assert!(baseline.save_snapshot(&dir, &mut doc).is_err());
        assert!(!main.exists());
        assert_eq!(read_document(&dir.join(BACKUP)).unwrap(), snapshot(1));

        fs::write(&main, &original).unwrap();
        baseline.save_snapshot(&dir, &mut doc).unwrap();
        assert_eq!(read_document(&main).unwrap(), doc);
        assert_eq!(fs::read(dir.join(BACKUP)).unwrap(), original);
        fs::write(&main, &external).unwrap();
        assert!(baseline.save_snapshot(&dir, &mut doc).is_err());
        assert_eq!(fs::read(&main).unwrap(), external);
    }

    #[test]
    fn changed_target_after_staging_cannot_replace_the_external_edit() {
        let dir = Dir::seed();
        let path = dir.join(MAIN);
        let original = encode(&snapshot(2)).unwrap();
        let updated = encode(&snapshot(3)).unwrap();
        for changed in [
            encode(&snapshot(9)).unwrap(),
            original[..16].to_vec(),
            [original.as_slice(), b" "].concat(),
        ] {
            fs::write(&path, &changed).unwrap();
            assert!(commit(&path, &updated, Some((&dir.join(BACKUP), &original))).is_err());
            assert_eq!(fs::read(&path).unwrap(), changed);
            assert_eq!(read_document(&dir.join(BACKUP)).unwrap(), snapshot(1));
            assert_eq!(dir.read_dir().unwrap().count(), 2);
        }
    }

    #[test]
    fn a_new_profile_cannot_overwrite_a_file_that_appeared_after_open() {
        let dir = Dir::new();
        let (mut doc, _, mut baseline) = open_profile(&dir).unwrap();
        let main = dir.join(MAIN);
        write_document(&main, &snapshot(42)).unwrap();
        assert!(baseline.save_snapshot(&dir, &mut doc).is_err());
        assert_eq!(read_document(&main).unwrap(), snapshot(42));
        assert!(!dir.join(BACKUP).exists());
    }

    #[test]
    fn unchanged_noncanonical_json_preserves_original_bytes_and_backup() {
        let dir = Dir::seed();
        let main = dir.join(MAIN);
        let pretty = serde_json::to_vec_pretty(&snapshot(2)).unwrap();
        fs::write(&main, &pretty).unwrap();
        let (mut doc, _, mut baseline) = open_profile(&dir).unwrap();
        baseline.save_snapshot(&dir, &mut doc).unwrap();
        assert_eq!(fs::read(main).unwrap(), pretty);
        assert_eq!(read_document(&dir.join(BACKUP)).unwrap(), snapshot(1));
    }

    #[test]
    fn failed_replacement_never_advances_the_published_cursor_and_retry_publishes_once() {
        use crate::{
            agent::{Access, Permissions},
            events::{Feed, Journal},
            model::Model,
            writer::Writer,
        };
        use std::time::Duration;
        let dir = Dir::new();
        let feed = Feed::default();
        let mut writer =
            Writer::new(dir.to_path_buf(), Baseline::default(), feed.clone(), || {}).unwrap();
        let mut m = Model::new(Document {
            events: Journal::fresh(),
            ..Default::default()
        });
        let p = Permissions {
            tasks: Access::Read,
            ..Default::default()
        };
        writer.finish(&m.doc).unwrap();
        let (_, cursor) = feed.next(None, p, Duration::ZERO).unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
            .open(dir.join(MAIN))
            .unwrap();
        m.add("发布测试");
        assert!(writer.finish(&m.doc).is_err());
        assert_eq!(
            feed.next(Some(&cursor), p, Duration::ZERO).unwrap(),
            (String::new(), cursor.clone())
        );
        assert!(read_document(&dir.join(MAIN)).unwrap().tasks.is_empty());
        drop(held);
        writer.finish(&m.doc).unwrap();
        writer.finish(&m.doc).unwrap();
        let (events, current) = feed.next(Some(&cursor), p, Duration::ZERO).unwrap();
        assert_eq!(events.matches("task_created").count(), 1);
        assert_ne!(cursor, current);
        assert!(read_document(&dir.join(BACKUP)).unwrap().tasks.is_empty());
        let restarted = Feed::default();
        restarted.publish(&read_document(&dir.join(MAIN)).unwrap().events);
        assert_eq!(
            restarted.next(Some(&cursor), p, Duration::ZERO).unwrap(),
            (events, current)
        );
    }

    #[test]
    fn first_v5_save_preserves_the_exact_legacy_file_across_rotations() {
        for version in [1, 2, 3, 4] {
            let dir = Dir::new();
            let legacy = serde_json::to_vec_pretty(&serde_json::json!({
                "version": version, "next_id": 1,
                "tasks":[{"id": 4,"text":"原清单","created_at":123}],
                "notes":[{"id": 12,"body":"便签"}],
                "settings":{"draft":"草稿"},
                "legacy_only_field": true
            }))
            .unwrap();
            fs::write(dir.join(MAIN), &legacy).unwrap();
            let (mut doc, notice) = load(&dir).unwrap();
            assert!(notice.is_none());
            assert_eq!(doc.version, SCHEMA_VERSION);
            assert_eq!(doc.next_id, 5);
            assert_eq!(doc.next_note_id, 13);
            assert_eq!(doc.settings.draft, "草稿");
            assert!(doc.tasks[0].tags.is_empty());
            assert_eq!(doc.tasks[0].source, "user");
            assert_eq!(doc.tasks[0].priority, "normal");
            assert!(!dir.join(PRE_V5).exists());
            assert_eq!(fs::read(dir.join(MAIN)).unwrap(), legacy);
            // Even an unchanged clean exit must commit the new version.
            save(&dir, &doc).unwrap();
            let raw: serde_json::Value =
                serde_json::from_slice(&fs::read(dir.join(MAIN)).unwrap()).unwrap();
            assert_eq!(raw["version"], SCHEMA_VERSION);
            assert_eq!(raw["next_note_id"], 13);
            assert_eq!(fs::read(dir.join(PRE_V5)).unwrap(), legacy);
            assert_eq!(fs::read(dir.join(BACKUP)).unwrap(), legacy);
            doc.notes.clear();
            doc.tasks[0].tags.push("学习".into());
            save(&dir, &doc).unwrap();
            assert_eq!(load(&dir).unwrap(), (doc, None));
            assert_ne!(fs::read(dir.join(BACKUP)).unwrap(), legacy);
            assert_eq!(fs::read(dir.join(PRE_V5)).unwrap(), legacy);
            assert_eq!(dir.read_dir().unwrap().count(), 3);
        }
    }

    #[test]
    fn legacy_recovery_preserves_the_only_known_good_copy() {
        let dir = Dir::new();
        let legacy = br#"{"version":2,"next_id":4,"tasks":[]}"#;
        fs::write(dir.join(BACKUP), legacy).unwrap();
        let (doc, warning) = load(&dir).unwrap();
        assert!(warning.is_some());
        save(&dir, &doc).unwrap();
        save(&dir, &snapshot(5)).unwrap();
        assert_eq!(fs::read(dir.join(PRE_V5)).unwrap(), legacy);
        assert_eq!(read_document(&dir.join(BACKUP)).unwrap(), doc);
    }

    #[test]
    fn migration_never_overwrites_a_conflicting_backup_and_can_retry() {
        let dir = Dir::new();
        let legacy = br#"{"version":2,"next_id":4,"tasks":[]}"#;
        fs::write(dir.join(MAIN), legacy).unwrap();
        fs::write(dir.join(PRE_V5), b"unrelated").unwrap();
        assert!(save(&dir, &snapshot(5)).is_err());
        assert_eq!(fs::read(dir.join(PRE_V5)).unwrap(), b"unrelated");
        assert_eq!(fs::read(dir.join(MAIN)).unwrap(), legacy);
        fs::remove_file(dir.join(PRE_V5)).unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
            .open(dir.join(MAIN))
            .unwrap();
        assert!(save(&dir, &snapshot(5)).is_err());
        drop(held);
        assert_eq!(fs::read(dir.join(PRE_V5)).unwrap(), legacy);
        save(&dir, &snapshot(5)).unwrap();
        assert_eq!(load(&dir).unwrap(), (snapshot(5), None));
        assert_eq!(fs::read(dir.join(PRE_V5)).unwrap(), legacy);
    }

    #[test]
    fn changed_saves_rotate_backup_and_unchanged_exit_preserves_it() {
        let dir = Dir::seed();
        for id in 3..=5 {
            save(&dir, &snapshot(id)).unwrap();
            save(&dir, &snapshot(id)).unwrap();
            assert_eq!(load(&dir).unwrap(), (snapshot(id), None));
            assert_eq!(read_document(&dir.join(BACKUP)).unwrap(), snapshot(id - 1));
        }
    }

    #[test]
    fn corrupt_main_recovers_last_snapshot() {
        let dir = Dir::seed();
        fs::write(dir.join(MAIN), b"{truncated").unwrap();
        assert!(save(&dir, &snapshot(3)).is_err());
        let (doc, notice) = load(&dir).unwrap();
        assert_eq!(doc, snapshot(1));
        assert!(notice.is_some());
        assert!(!dir.join(MAIN).exists());
        save(&dir, &doc).unwrap();
        assert!(
            dir.read_dir()
                .unwrap()
                .any(|f| fs::read(f.unwrap().path()).unwrap() == b"{truncated")
        );
        assert_eq!(load(&dir).unwrap(), (doc, None));
    }

    #[test]
    fn missing_main_recovers_backup_after_interrupted_replace() {
        let dir = Dir::seed();
        fs::remove_file(dir.join(MAIN)).unwrap();
        let (doc, notice) = load(&dir).unwrap();
        assert_eq!(doc, snapshot(1));
        assert!(notice.is_some());
        save(&dir, &snapshot(3)).unwrap();
        assert_eq!(read_document(&dir.join(BACKUP)).unwrap(), snapshot(1));
    }

    #[test]
    fn future_schema_is_never_overwritten() {
        let dir = Dir::seed();
        let future = br#"{"version":99}"#;
        fs::write(dir.join(MAIN), future).unwrap();
        assert!(load(&dir).is_err());
        assert!(save(&dir, &snapshot(3)).is_err());
        assert_eq!(fs::read(dir.join(MAIN)).unwrap(), future);
        assert_eq!(read_document(&dir.join(BACKUP)).unwrap(), snapshot(1));
    }

    #[test]
    fn no_valid_copy_fails_closed() {
        let dir = Dir::new();
        fs::write(dir.join(MAIN), b"bad").unwrap();
        assert!(load(&dir).is_err());
        assert_eq!(fs::read(dir.join(MAIN)).unwrap(), b"bad");
    }

    #[test]
    fn unreadable_and_oversized_files_are_not_treated_as_corrupt() {
        let dir = Dir::seed();
        let main = dir.join(MAIN);
        let f = OpenOptions::new()
            .write(true)
            .share_mode(0)
            .open(&main)
            .unwrap();
        assert!(load(&dir).is_err());
        assert!(save(&dir, &snapshot(3)).is_err());
        f.set_len(LIMIT as u64 + 1).unwrap();
        drop(f);
        assert!(read_document(&main).is_err());
        assert!(load(&dir).is_err());
        assert!(save(&dir, &snapshot(3)).is_err());
        assert_eq!(main.metadata().unwrap().len(), LIMIT as u64 + 1);
    }

    #[test]
    fn replace_denied_keeps_previous_snapshot_and_cleans_temp() {
        let dir = Dir::seed();
        // Allow validation reads but block DELETE on the original file.
        let held = OpenOptions::new()
            .read(true)
            .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
            .open(dir.join(MAIN))
            .unwrap();
        assert!(save(&dir, &snapshot(3)).is_err());
        drop(held);
        assert_eq!(load(&dir).unwrap(), (snapshot(2), None));
        assert_eq!(read_document(&dir.join(BACKUP)).unwrap(), snapshot(1));
        assert_eq!(dir.read_dir().unwrap().count(), 2);
        save(&dir, &snapshot(3)).unwrap();
    }

    #[test]
    fn locked_backup_prevents_rotation() {
        let dir = Dir::seed();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(dir.join(BACKUP))
            .unwrap();
        assert!(save(&dir, &snapshot(3)).is_err());
        drop(held);
        assert_eq!(load(&dir).unwrap(), (snapshot(2), None));
        assert_eq!(read_document(&dir.join(BACKUP)).unwrap(), snapshot(1));
        assert_eq!(dir.read_dir().unwrap().count(), 2);
    }

    #[test]
    fn temp_and_export_collisions_never_truncate_existing_files() {
        let dir = Dir::new();
        let dest = dir.join("export.json");
        let other = dir.join("export.tmp");
        fs::write(&other, b"unrelated").unwrap();
        write_document(&dest, &snapshot(1)).unwrap();
        assert!(write_document(&dest, &snapshot(2)).is_err());
        assert_eq!(read_document(&dest).unwrap(), snapshot(1));
        assert_eq!(fs::read(other).unwrap(), b"unrelated");
        assert_eq!(dir.read_dir().unwrap().count(), 2);
    }

    #[test]
    fn directory_lock_excludes_other_writers_and_releases_on_close() {
        let dir = Dir::new();
        let held = lock_directory(&dir).unwrap();
        assert!(lock_directory(&dir.join(".")).is_err());
        drop(held);
        assert!(lock_directory(&dir).is_ok());
    }

    #[test]
    fn invalid_and_oversized_output_never_replace_a_readable_document() {
        let dir = Dir::seed();
        let mut doc = snapshot(3);
        doc.version = 99;
        assert!(save(&dir, &doc).is_err());
        doc.version = SCHEMA_VERSION;
        doc.notes = (0..60)
            .map(|id| crate::model::Note {
                id,
                body: "中".repeat(195_000),
                ..Default::default()
            })
            .collect();
        assert_eq!(save(&dir, &doc).unwrap_err(), TOO_LARGE);
        assert_eq!(load(&dir).unwrap(), (snapshot(2), None));
        assert_eq!(read_document(&dir.join(BACKUP)).unwrap(), snapshot(1));
    }
}
