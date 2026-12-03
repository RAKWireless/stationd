//! The store of CUPS-provided credential sets and URIs in `credentials_dir`.
//!
//! Each category (`tc`, `cups`) keeps its sets as numbered generation folders,
//! `<cat>.d/<n>/`, holding `<cat>.trust`, `<cat>.crt`, `<cat>.key` and `<cat>.uri`, the
//! names a Basic Station uses. An empty file means the element is absent. A one-line
//! pointer file, `<cat>.current`, names the generation in use. Without it, the config
//! files are used.
//!
//! A commit writes and syncs a complete new folder first, then replaces the pointer with
//! one `rename`. That rename is the only point at which the set in use changes. Before it,
//! the old set is in use; after it, the new one. No file of a set in use is ever
//! rewritten, so no failure or crash can leave trust, certificate and key from different
//! sets. Renaming each file over its live copy in turn, as a marker scheme does, can.
//!
//! Older folders are only removed once the directory holding the pointer has been synced.
//! Until then a power cut can bring the old pointer back, and the folder it names must
//! still be there. How far that holds depends on the filesystem honouring `fsync` and an
//! atomic `rename`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result};
use log::{error, info, warn};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

use super::{Category, Element, blob};

/// Serialises every access to the store: commits, recovery, import, and the reads behind
/// `effective()`. A reader therefore never sees a pointer naming a folder that is being
/// removed, and the bytes it returns all come from one generation.
pub(crate) static STORE_LOCK: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    // The lock guards no data, so a panic elsewhere leaves nothing inconsistent behind.
    STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a commit writes. A `None` element is carried over from the current generation.
#[derive(Debug, Default)]
pub struct Update {
    pub uri: Option<String>,
    pub cred: Option<blob::Split>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    pub number: u32,
    pub dir: PathBuf,
}

/// The outcome of importing the files of 0.4.0 and earlier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Import {
    /// The legacy files were committed as a generation and renamed `.imported`.
    Imported,
    /// A valid current generation already existed; the legacy files were only renamed.
    Finished,
    /// The legacy blob didn't split or validate; it was left in place.
    Invalid,
    /// The pointer exists but is damaged; nothing was touched.
    Damaged,
    /// No legacy file.
    Nothing,
}

/// The current generation's contents, read under the lock.
#[derive(Debug)]
pub struct Stored {
    pub generation: u32,
    pub previous: Option<u32>,
    pub trust: Option<Element>,
    pub cert: Option<Element>,
    pub key: Option<Element>,
    pub uri: String,
}

/// Steps of a commit and of recovery, for injecting failures in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    CreateFolder,
    WriteElement(usize),
    SyncElement(usize),
    SyncFolder,
    SyncGenerations,
    WritePointer,
    SyncPointer,
    Rename,
    SyncDir,
    Prune,
}

#[cfg(test)]
thread_local! {
    static FAIL_AT: std::cell::Cell<Option<Step>> = const { std::cell::Cell::new(None) };
}

/// Makes `step` fail on this thread until cleared.
#[cfg(test)]
pub(crate) fn fail_at(step: Option<Step>) {
    FAIL_AT.with(|f| f.set(step));
}

fn check(step: Step) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_AT.with(|f| f.get()) == Some(step) {
        return Err(io::Error::other(format!("injected failure at {:?}", step)));
    }
    let _ = step;
    Ok(())
}

pub fn pointer_path(dir: &Path, cat: Category) -> PathBuf {
    dir.join(format!("{}.current", cat.prefix()))
}

fn tmp_pointer_path(dir: &Path, cat: Category) -> PathBuf {
    dir.join(format!("{}.current.tmp", cat.prefix()))
}

pub fn generations_dir(dir: &Path, cat: Category) -> PathBuf {
    dir.join(format!("{}.d", cat.prefix()))
}

/// The four file names inside a generation folder: trust, certificate, key, URI.
pub fn element_files(cat: Category) -> [String; 4] {
    let p = cat.prefix();
    [
        format!("{}.trust", p),
        format!("{}.crt", p),
        format!("{}.key", p),
        format!("{}.uri", p),
    ]
}

enum Pointer {
    Missing,
    Valid(Generation),
    Damaged(String),
}

/// A generation number as written in the pointer: decimal, no sign, no leading zero.
fn parse_number(s: &str) -> Option<u32> {
    let n: u32 = s.parse().ok()?;
    (n > 0 && n.to_string() == s).then_some(n)
}

/// The first element file missing from a generation folder, if any.
fn missing_element(gen_dir: &Path, cat: Category) -> Option<String> {
    element_files(cat)
        .into_iter()
        .find(|name| !gen_dir.join(name).is_file())
}

fn read_pointer(dir: &Path, cat: Category) -> Pointer {
    let text = match fs::read_to_string(pointer_path(dir, cat)) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Pointer::Missing,
        Err(e) => return Pointer::Damaged(format!("unreadable: {}", e)),
    };
    let Some(number) = parse_number(text.trim()) else {
        return Pointer::Damaged("does not hold a generation number".into());
    };
    let gen_dir = generations_dir(dir, cat).join(number.to_string());
    if !gen_dir.is_dir() {
        return Pointer::Damaged(format!("names generation {}, which does not exist", number));
    }
    if let Some(missing) = missing_element(&gen_dir, cat) {
        return Pointer::Damaged(format!("names generation {}, which has no {}", number, missing));
    }
    Pointer::Valid(Generation {
        number,
        dir: gen_dir,
    })
}

/// The numbers of the generation folders. Entries that aren't numbers are left alone.
fn numbered(dir: &Path, cat: Category) -> io::Result<Vec<u32>> {
    let entries = match fs::read_dir(generations_dir(dir, cat)) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut numbers = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Some(n) = entry.file_name().to_str().and_then(parse_number)
            && entry.path().is_dir()
        {
            numbers.push(n);
        }
    }
    numbers.sort_unstable();
    Ok(numbers)
}

fn current_locked(dir: &Path, cat: Category) -> Option<Generation> {
    match read_pointer(dir, cat) {
        Pointer::Valid(g) => Some(g),
        Pointer::Missing => None,
        Pointer::Damaged(reason) => {
            error!(
                "{}: {}; using the config files for the {} set",
                pointer_path(dir, cat).display(),
                reason,
                cat
            );
            None
        }
    }
}

fn previous_locked(dir: &Path, cat: Category, number: u32) -> Option<u32> {
    let gens = generations_dir(dir, cat);
    numbered(dir, cat)
        .ok()?
        .into_iter()
        .filter(|&n| n < number && missing_element(&gens.join(n.to_string()), cat).is_none())
        .max()
}

/// The generation in use, if the pointer names a complete one. A damaged pointer is
/// logged and gives `None`, so the config files are used.
pub fn current(dir: &Path, cat: Category) -> Option<Generation> {
    let _guard = lock();
    current_locked(dir, cat)
}

/// The highest complete generation below the current one: the backup.
pub fn previous(dir: &Path, cat: Category) -> Option<Generation> {
    let _guard = lock();
    let current = current_locked(dir, cat)?;
    let number = previous_locked(dir, cat, current.number)?;
    Some(Generation {
        number,
        dir: generations_dir(dir, cat).join(number.to_string()),
    })
}

fn read_elements(gen_dir: &Path, cat: Category) -> io::Result<[(String, Vec<u8>); 4]> {
    let names = element_files(cat);
    let read = |i: usize| -> io::Result<(String, Vec<u8>)> {
        let path = gen_dir.join(&names[i]);
        let bytes = fs::read(&path)?;
        Ok((path.display().to_string(), bytes))
    };
    Ok([read(0)?, read(1)?, read(2)?, read(3)?])
}

fn element((name, bytes): (String, Vec<u8>)) -> Option<Element> {
    (!bytes.is_empty()).then_some(Element { name, bytes })
}

/// Reads the current generation's elements and URI in one go, under the lock.
pub fn read_current(dir: &Path, cat: Category) -> Option<Stored> {
    let _guard = lock();
    let generation = current_locked(dir, cat)?;
    let [trust, cert, key, uri] = match read_elements(&generation.dir, cat) {
        Ok(elements) => elements,
        Err(e) => {
            error!(
                "{}: {}; using the config files for the {} set",
                generation.dir.display(),
                e,
                cat
            );
            return None;
        }
    };
    Some(Stored {
        generation: generation.number,
        previous: previous_locked(dir, cat, generation.number),
        trust: element(trust),
        cert: element(cert),
        key: element(key),
        uri: String::from_utf8_lossy(&uri.1).trim().to_string(),
    })
}

fn create_dir_private(path: &Path, recursive: bool) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)
}

fn write_private(path: &Path, bytes: &[u8], write: Step, sync: Step) -> io::Result<()> {
    check(write)?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut f = opts.open(path)?;
    f.write_all(bytes)?;
    check(sync)?;
    f.sync_all()
}

/// Syncs a directory, so that the entries created, removed or renamed in it are on disk.
fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Removes the generation folders above `number`, and those below it except the highest.
/// Whatever the pointer names, that keeps `number` and the backup before it.
fn prune_locked(dir: &Path, cat: Category, number: u32) -> io::Result<()> {
    check(Step::Prune)?;
    let numbers = numbered(dir, cat)?;
    let backup = numbers.iter().copied().filter(|&n| n < number).max();
    let gens = generations_dir(dir, cat);
    let mut first_error = None;
    for n in numbers {
        if n == number || Some(n) == backup {
            continue;
        }
        if let Err(e) = fs::remove_dir_all(gens.join(n.to_string())) {
            first_error.get_or_insert(e);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Commits `update` as a new generation and makes it current.
pub fn commit(dir: &Path, cat: Category, update: &Update) -> Result<Generation> {
    let _guard = lock();
    commit_locked(dir, cat, update)
}

fn commit_locked(dir: &Path, cat: Category, update: &Update) -> Result<Generation> {
    let gens = generations_dir(dir, cat);
    create_dir_private(&gens, true).with_context(|| format!("create {}", gens.display()))?;
    let current = current_locked(dir, cat);
    let number = numbered(dir, cat)
        .with_context(|| format!("list {}", gens.display()))?
        .last()
        .map_or(Some(1), |n| n.checked_add(1))
        .context("no generation number left")?;
    let gen_dir = gens.join(number.to_string());

    // Each element comes from the update, or is carried over from the current generation.
    let carried = match &current {
        Some(g) => Some(read_elements(&g.dir, cat).with_context(|| format!("read {}", g.dir.display()))?),
        None => None,
    };
    let from_current = |i: usize| carried.as_ref().map(|c| c[i].1.clone()).unwrap_or_default();
    let [trust, cert, key] = match &update.cred {
        Some(s) => [
            s.trust.clone(),
            s.cert.clone().unwrap_or_default(),
            s.key.clone().unwrap_or_default(),
        ],
        None => [from_current(0), from_current(1), from_current(2)],
    };
    let uri = match &update.uri {
        Some(uri) => uri.as_bytes().to_vec(),
        None => from_current(3),
    };
    let contents = [trust, cert, key, uri];

    let names = element_files(cat);
    let pointer = pointer_path(dir, cat);
    let tmp = tmp_pointer_path(dir, cat);
    let before_commit = || -> io::Result<()> {
        check(Step::CreateFolder)?;
        create_dir_private(&gen_dir, false)?;
        for (i, name) in names.iter().enumerate() {
            write_private(&gen_dir.join(name), &contents[i], Step::WriteElement(i), Step::SyncElement(i))?;
        }
        check(Step::SyncFolder)?;
        sync_dir(&gen_dir)?;
        check(Step::SyncGenerations)?;
        sync_dir(&gens)?;
        match fs::remove_file(&tmp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        write_private(&tmp, format!("{}\n", number).as_bytes(), Step::WritePointer, Step::SyncPointer)?;
        check(Step::Rename)?;
        fs::rename(&tmp, &pointer)
    };
    if let Err(e) = before_commit() {
        // The pointer still names the previous generation. The new folder is above it and
        // unused; if removing it fails too, recovery at the next start removes it.
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_dir_all(&gen_dir);
        return Err(anyhow::Error::new(e).context(format!(
            "commit {} generation {} in {}; the previous set stays in use",
            cat,
            number,
            dir.display()
        )));
    }

    // Committed: the new set is in use from here on.
    match check(Step::SyncDir).and_then(|_| sync_dir(dir)) {
        Ok(()) => {
            if let Err(e) = prune_locked(dir, cat, number) {
                warn!(
                    "Committed {} generation {}, but removing older generations in {} failed: {}",
                    cat,
                    number,
                    gens.display(),
                    e
                );
            }
        }
        Err(e) => warn!(
            "Committed {} generation {}, but syncing {} failed: {}. After a power loss the previous generation may be current again, so no generation is removed",
            cat,
            number,
            dir.display(),
            e
        ),
    }

    info!(
        "Committed CUPS-provided {} set as generation {} (previous: {})",
        cat,
        number,
        current.map_or("none".to_string(), |g| g.number.to_string())
    );
    Ok(Generation {
        number,
        dir: gen_dir,
    })
}

/// Cleans up after a crash, at startup: removes an unfinished pointer, and the folders
/// around the current generation that a finished commit would have removed.
pub fn recover(dir: &Path, cat: Category) -> Result<()> {
    let _guard = lock();
    let tmp = tmp_pointer_path(dir, cat);
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            warn!("Removing {}: {}", tmp.display(), e);
        }
        _ => {}
    }
    match read_pointer(dir, cat) {
        Pointer::Valid(g) => match check(Step::SyncDir).and_then(|_| sync_dir(dir)) {
            // The pointer read is now the durable one, so the folders it doesn't keep can go.
            Ok(()) => prune_locked(dir, cat, g.number)
                .with_context(|| format!("remove old generations in {}", generations_dir(dir, cat).display()))?,
            Err(e) => warn!(
                "Syncing {}: {}; keeping every {} generation until it succeeds",
                dir.display(),
                e,
                cat
            ),
        },
        // An operator who removed the pointer to use the config files keeps the
        // generations for a later restore; the next commit prunes them.
        Pointer::Missing => {}
        Pointer::Damaged(reason) => error!(
            "{}: {}; the generations in {} are left for the operator, and the config files are used",
            pointer_path(dir, cat).display(),
            reason,
            generations_dir(dir, cat).display()
        ),
    }
    Ok(())
}

fn rename_imported(paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        let mut target = path.as_os_str().to_owned();
        target.push(".imported");
        fs::rename(path, &target).with_context(|| format!("rename {}", path.display()))?;
    }
    Ok(())
}

fn validate_generation(g: &Generation, cat: Category) -> Result<()> {
    let [trust, cert, key, _] = read_elements(&g.dir, cat)?;
    if trust.1.is_empty() {
        // A generation with only a URI.
        return Ok(());
    }
    fn present(bytes: &[u8]) -> Option<&[u8]> {
        (!bytes.is_empty()).then_some(bytes)
    }
    super::validate(&trust.1, present(&cert.1), present(&key.1), &g.dir.display().to_string())
}

fn list(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Imports the `tc.cred`, `cups.cred` and `tc.uri` that 0.4.0 and earlier wrote, once.
///
/// The legacy files are only renamed once a current generation has been validated, so a
/// damaged store never costs the operator the legacy copy.
pub fn import_legacy(dir: &Path, cat: Category) -> Result<Import> {
    let _guard = lock();
    let cred = dir.join(format!("{}.cred", cat.prefix()));
    let uri = (cat == Category::Tc).then(|| dir.join("tc.uri"));
    let legacy: Vec<PathBuf> = [Some(cred.clone()), uri.clone()]
        .into_iter()
        .flatten()
        .filter(|p| p.exists())
        .collect();
    if legacy.is_empty() {
        return Ok(Import::Nothing);
    }
    let pointer = pointer_path(dir, cat);

    match read_pointer(dir, cat) {
        Pointer::Valid(g) => match validate_generation(&g, cat) {
            Ok(()) => {
                rename_imported(&legacy)?;
                info!(
                    "{}: already imported or replaced by generation {}; renamed with an .imported suffix",
                    list(&legacy),
                    g.number
                );
                Ok(Import::Finished)
            }
            Err(e) => {
                error!(
                    "{} names generation {}, which doesn't validate ({:#}); keeping {} for the operator",
                    pointer.display(),
                    g.number,
                    e,
                    list(&legacy)
                );
                Ok(Import::Damaged)
            }
        },
        Pointer::Damaged(reason) => {
            error!(
                "{}: {}; keeping {} for the operator. Delete the pointer to import them at the next start",
                pointer.display(),
                reason,
                list(&legacy)
            );
            Ok(Import::Damaged)
        }
        Pointer::Missing => {
            let split = if cred.exists() {
                let bytes = fs::read(&cred).with_context(|| format!("read {}", cred.display()))?;
                let checked = blob::split(&bytes).and_then(|s| {
                    super::validate(&s.trust, s.cert.as_deref(), s.key.as_deref(), &cred.display().to_string())?;
                    Ok(s)
                });
                match checked {
                    Ok(s) => {
                        if s.ignored_tail > 0 {
                            warn!(
                                "{}: {} bytes after the key ignored",
                                cred.display(),
                                s.ignored_tail
                            );
                        }
                        Some(s)
                    }
                    Err(e) => {
                        warn!(
                            "{}: not imported ({:#}); it is left in place, and the config files stay in use",
                            cred.display(),
                            e
                        );
                        return Ok(Import::Invalid);
                    }
                }
            } else {
                None
            };
            let uri = match &uri {
                Some(path) if path.exists() => {
                    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
                    Some(text.trim().to_string()).filter(|u| !u.is_empty())
                }
                _ => None,
            };
            let generation = if split.is_some() || uri.is_some() {
                Some(commit_locked(dir, cat, &Update { uri, cred: split })?.number)
            } else {
                None
            };
            rename_imported(&legacy)?;
            match generation {
                Some(n) => info!(
                    "Imported {} from an earlier version as {} generation {}",
                    list(&legacy),
                    cat,
                    n
                ),
                None => info!("{}: empty; renamed with an .imported suffix", list(&legacy)),
            }
            Ok(Import::Imported)
        }
    }
}
