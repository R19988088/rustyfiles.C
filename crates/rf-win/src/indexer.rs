//! Keeps [`crate::nameindex::Index`]es of chosen roots (drives) ready for searching.
//!
//! [`start`] loads each root's saved index (usable at once), then catches up with what changed
//! while the app wasn't running: from the volume's change journal when it can tell (only the
//! changed folders are listed again, see [`crate::usn`]), else by walking the root again in the
//! background and swapping the fresh index in. A recursive watcher on
//! each root collects changed folders; once a second they are listed again
//! ([`crate::nameindex::Index::refresh_dirs`]). Indexes are saved after a build and at most every
//! ten minutes while they change. [`stop`] ends it all.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};
use parking_lot::{Mutex, RwLock};

use crate::nameindex::Index;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Nothing usable yet: the first walk is running.
    Building,
    /// Searchable (a saved index may be refreshing behind it).
    Ready,
    /// The root couldn't be indexed.
    Failed,
}

struct Slot {
    root: PathBuf,
    file: PathBuf,
    index: RwLock<Option<Index>>,
    state: AtomicU8,
    dirty: Mutex<HashSet<PathBuf>>,
    changed_since_save: AtomicBool,
    /// Followed through the volume's change journal (NTFS) instead of a recursive watcher.
    journaled: bool,
    /// A network share (SMB): walked like any root, but its watcher is not to be trusted — a
    /// re-walk keeps it honest (see [`follow`]).
    network: bool,
    /// A cloud drive (Google Drive for desktop and the like): a fixed, internal volume with no
    /// change journal. Its watcher misses what changed on the other side (a file added on the
    /// web or another PC), so it is walked again now and then, like a share.
    cloud: bool,
    /// A re-walk of a network root is running on a thread of its own.
    rescanning: AtomicBool,
    /// The folder of the saved indexes: changes in it are not the root's.
    ignore: PathBuf,
    /// The recursive watcher on the root (none on a journaled root), and since when the root is let go of ([`release_drive`]).
    hold: Mutex<Hold>,
}

#[derive(Default)]
struct Hold {
    watcher: Option<notify::RecommendedWatcher>,
    released: Option<Instant>,
}

/// How long a root that was let go of for an eject is left alone before it is watched again, if it is still there.
const RELEASE_GRACE: Duration = Duration::from_secs(20);

/// A recursive watcher on the slot's root that collects the folders something changed in. The watcher holds the root's folder
/// open for as long as it lives.
fn watch(slot: &Arc<Slot>) -> Option<notify::RecommendedWatcher> {
    // (weak: the watcher is kept in the slot itself)
    let weak = Arc::downgrade(slot);
    let made = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else { return };
        if matches!(ev.kind, notify::EventKind::Access(_)) {
            return;
        }
        let Some(slot) = weak.upgrade() else { return };
        let mut d = slot.dirty.lock();
        for p in ev.paths {
            if p.starts_with(&slot.ignore) {
                continue;
            }
            if let Some(parent) = p.parent() {
                d.insert(parent.to_path_buf());
            }
        }
    });
    match made {
        Ok(mut w) => match w.watch(&slot.root, RecursiveMode::Recursive) {
            Ok(()) => Some(w),
            Err(e) => {
                log::info!("indexer: no watch on {}: {e}", slot.root.display());
                None
            }
        },
        Err(e) => {
            log::info!("indexer: watcher: {e}");
            None
        }
    }
}

/// Whether `root` is on drive `letter` (`D:\...`).
fn on_drive(root: &Path, letter: char) -> bool {
    let s = root.to_string_lossy();
    let mut c = s.chars();
    c.next().is_some_and(|l| l.eq_ignore_ascii_case(&letter)) && c.next() == Some(':')
}

/// Lets go of every indexed root on drive `letter`, for an eject: the watcher on it is closed and the root is left alone until it
/// has stayed for [`RELEASE_GRACE`] (then it is watched again and walked once the PC is idle, as what changed meanwhile was not
/// seen). Gives the number of roots let go of.
///
/// WHY (issue 622, measured on 2026-12-05 on an external SSD formatted exFAT: `holders_probe` and the log of a failed eject both
/// showed this process holding `\\?\D:\` as "a folder being watched"). A volume with no change journal (exFAT, FAT32) is followed
/// with a recursive watcher on its root, which keeps the root open for good. A tab on the drive goes Home when the drive is to be
/// removed; this watcher did not hear of it, so an indexed external disk without a journal could never be ejected while
/// rustyfiles ran, from its own sidebar or from Windows. Not covered: a walk of the drive that is running at that moment (it
/// holds folders open until it ends).
pub fn release_drive(letter: char) -> usize {
    let slots: Vec<Arc<Slot>> = service().lock().as_ref().map(|s| s.slots.clone()).unwrap_or_default();
    let mut n = 0;
    for slot in slots.iter().filter(|s| !s.journaled && !s.network && on_drive(&s.root, letter)) {
        release(slot);
        n += 1;
        log::info!("indexer: {} is let go of for an eject", slot.root.display());
    }
    n
}

fn release(slot: &Slot) {
    let watcher = {
        let mut h = slot.hold.lock();
        h.released = Some(Instant::now());
        h.watcher.take()
    };
    // (dropped outside the lock: closing it waits for its thread)
    drop(watcher);
}

/// How long nobody has touched the keyboard or mouse before a walk that can wait starts: a walk reads the whole drive (minutes and
/// audible on a hard drive, a burst on every core on an SSD). WHY (Discord, 2026-11-23: fans at full speed for days on an older PC
/// with hard drives, gone once rustyfiles was uninstalled).
const IDLE_BEFORE_WALK: Duration = Duration::from_secs(60);

/// How often a network root (SMB) is walked again whole: its change reports cannot be counted on
/// (a watcher on a share may report nothing at all), so this is what keeps its index honest.
const RESCAN_NETWORK: Duration = Duration::from_secs(30 * 60);

/// Time since the last keyboard or mouse input in this session.
fn idle_for() -> Duration {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    if !unsafe { GetLastInputInfo(&mut li) }.as_bool() {
        return Duration::MAX;
    }
    Duration::from_millis(unsafe { GetTickCount() }.wrapping_sub(li.dwTime) as u64)
}

/// Waits until the PC has been idle for [`IDLE_BEFORE_WALK`]; false when cancelled meanwhile.
fn wait_until_idle(root: &Path, cancel: &AtomicBool) -> bool {
    // (tests walk temporary folders and must not wait for the person at the keyboard)
    if cfg!(test) {
        return true;
    }
    let mut said = false;
    while !cancel.load(Ordering::Relaxed) {
        if idle_for() >= IDLE_BEFORE_WALK {
            return true;
        }
        if !said {
            log::info!("indexer: {}: walking once the PC is idle", root.display());
            said = true;
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    false
}

struct Service {
    slots: Vec<Arc<Slot>>,
    cancel: Arc<AtomicBool>,
}

static SERVICE: OnceLock<Mutex<Option<Service>>> = OnceLock::new();

fn service() -> &'static Mutex<Option<Service>> {
    SERVICE.get_or_init(|| Mutex::new(None))
}

fn file_for(dir: &Path, root: &Path) -> PathBuf {
    let tag: String = root.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect();
    dir.join(format!("{}.rfidx", tag.trim_matches('_')))
}

/// Indexes `roots`, saving the indexes in `dir`. Replaces a running set.
pub fn start(roots: Vec<PathBuf>, dir: PathBuf) {
    stop();
    let _ = std::fs::create_dir_all(&dir);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut slots = Vec::new();
    for root in roots {
        let journaled = crate::usn::query(&root).is_some();
        let network = crate::drives::is_network_path(&root);
        let cloud = !journaled && !network && is_cloud_drive(&root);
        let slot = Arc::new(Slot {
            file: file_for(&dir, &root),
            root,
            index: RwLock::new(None),
            state: AtomicU8::new(State::Building as u8),
            dirty: Mutex::new(HashSet::new()),
            changed_since_save: AtomicBool::new(false),
            journaled,
            network,
            cloud,
            rescanning: AtomicBool::new(false),
            ignore: dir.clone(),
            hold: Mutex::new(Hold::default()),
        });
        // NTFS: the change journal says which folders changed, once a second (cheaper than a
        // watcher on a whole drive, which a build floods with events, and it can't overflow)
        if slot.journaled {
            slots.push(slot);
            continue;
        }
        // changed folders, collected from the start (a walk running meanwhile misses nothing:
        // the fresh index is refreshed with them once it's swapped in)
        slot.hold.lock().watcher = watch(&slot);
        slots.push(slot);
    }
    for slot in &slots {
        let (slot, cancel) = (slot.clone(), cancel.clone());
        let _ = std::thread::Builder::new().name("rf-indexer".into()).spawn(move || run(slot, cancel));
    }
    *service().lock() = Some(Service { slots, cancel });
}

/// Stops indexing (the indexes are dropped; saved files stay).
pub fn stop() {
    if let Some(s) = service().lock().take() {
        s.cancel.store(true, Ordering::Relaxed);
        for slot in &s.slots {
            // (the watcher's callback only holds the slot weakly, but the slot holds the watcher: let it go here)
            let watcher = slot.hold.lock().watcher.take();
            drop(watcher);
            save(slot);
        }
    }
}

fn save(slot: &Slot) {
    if !slot.changed_since_save.swap(false, Ordering::Relaxed) {
        // unchanged: only the journal position moves on (16 bytes, not the whole file); a file
        // that doesn't match the index is written whole below
        match slot.index.read().as_ref().map(|ix| ix.save_position(&slot.file)) {
            None | Some(Ok(true)) => return,
            Some(_) => {}
        }
    }
    // compacting changes ids: the only step that needs the index to itself
    {
        let mut guard = slot.index.write();
        if let Some(ix) = guard.as_mut() {
            if ix.len() > 0 && ix.len() - ix.live() > ix.len() / 5 {
                ix.compact();
            }
        }
    }
    // writing the file only reads it: searches go on meanwhile
    if let Some(ix) = slot.index.read().as_ref() {
        if let Err(e) = ix.save(&slot.file) {
            log::info!("indexer: saving {}: {e}", slot.file.display());
        }
    }
}

fn run(slot: Arc<Slot>, cancel: Arc<AtomicBool>) {
    // 1. the saved index, searchable at once
    match Index::load(&slot.file) {
        Ok(ix) if ix.root() == slot.root => {
            log::info!("indexer: {} loaded, {} entries", slot.root.display(), ix.live());
            *slot.index.write() = Some(ix);
            slot.state.store(State::Ready as u8, Ordering::Relaxed);
        }
        _ => {}
    }
    // 2. what changed while the app was closed: from the change journal, else a fresh walk
    let t = Instant::now();
    // (the folders are listed with no lock held: searches use the loaded index meanwhile)
    // (the read guard must be gone before the catch-up: it ends by taking the write lock, and a guard kept to the end of the statement
    // made the thread wait for itself, holding every search of the drive behind the waiting writer: the C: index of a PC whose journal
    // still had the saved position was never searched nor saved again)
    let loaded = slot.index.read().is_some();
    let caught = loaded.then(|| crate::nameindex::catch_up_locked(&slot.index, &cancel));
    match caught {
        Some(Ok(n)) => {
            log::info!("indexer: {} caught up from the change journal in {:.2} s, {n} folders listed again", slot.root.display(), t.elapsed().as_secs_f32());
            slot.changed_since_save.store(true, Ordering::Relaxed);
            save(&slot);
            follow(slot, &cancel);
            return;
        }
        Some(Err(e)) => {
            let saved = slot.index.read().as_ref().and_then(|ix| ix.journal());
            log::info!("indexer: {}: the change journal can't tell ({e:?}; saved at {saved:?}, journal now {:?}), walking", slot.root.display(), crate::usn::query(&slot.root));
        }
        None => {}
    }
    // A drive with no index at all is walked now, a hard drive too: until that walk is done a search of the whole PC finds nothing on
    // it, and the person is already typing in the box. A walk that only brings a saved index up to date still waits for the PC to be
    // idle — the saved index answers meanwhile, and a walk of a hard disk is minutes of seeking one can hear (IDLE_BEFORE_WALK).
    if loaded && !wait_until_idle(&slot.root, &cancel) {
        return;
    }
    let fresh = Index::build(&slot.root, &cancel);
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    log::info!("indexer: {} walked in {:.1} s, {} entries, {} MB", slot.root.display(), t.elapsed().as_secs_f32(), fresh.live(), fresh.memory() >> 20);
    if fresh.is_empty() && slot.index.read().is_none() {
        slot.state.store(State::Failed as u8, Ordering::Relaxed);
    } else {
        *slot.index.write() = Some(fresh);
        slot.state.store(State::Ready as u8, Ordering::Relaxed);
        slot.changed_since_save.store(true, Ordering::Relaxed);
        save(&slot);
    }
    follow(slot, &cancel);
}

/// 3. keeps up with changes until cancelled.
fn follow(slot: Arc<Slot>, cancel: &Arc<AtomicBool>) {
    if slot.journaled {
        return follow_journal(&slot, cancel);
    }
    let mut last_save = Instant::now();
    // A share's change reports are not to be trusted (many servers send few or none): once in
    // a while the root is walked again on a thread of its own, so a forgotten rename or a
    // dropped watch does not grow into a stale index. The index on hand keeps answering
    // searches meanwhile, and an empty walk (the share away) changes nothing.
    let rescan_period = (slot.network || slot.cloud).then_some(RESCAN_NETWORK);
    let mut last_rescan = Instant::now();
    // The journal position one round ago: by now the watcher has reported every change
    // before it and the folders were listed again, so the saved index is current up to there
    // (a start reads from it; reading a little twice costs nothing).
    let mut seen = crate::usn::query(&slot.root).map(|j| j.next);
    while !cancel.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_secs(1));
        // let go of for an eject ([`release_drive`]): nothing on the drive is touched until it has stayed past the grace time; then
        // it is watched again, and walked again once the PC is idle (what changed meanwhile was not seen)
        let released = slot.hold.lock().released;
        if let Some(since) = released {
            if since.elapsed() < RELEASE_GRACE || !slot.root.exists() {
                continue;
            }
            let again = watch(&slot);
            let stayed = {
                let mut h = slot.hold.lock();
                // (let go of again while the watcher was being made: it stays let go of, and this watcher is dropped)
                let same = h.released == Some(since);
                if same {
                    h.released = None;
                    h.watcher = again;
                }
                same
            };
            if !stayed {
                continue;
            }
            log::info!("indexer: {} stayed: watched again", slot.root.display());
            if !slot.rescanning.swap(true, Ordering::Relaxed) {
                let (s2, c2) = (slot.clone(), cancel.clone());
                let _ = std::thread::Builder::new().name("rf-indexer".into()).spawn(move || {
                    if wait_until_idle(&s2.root, &c2) && s2.hold.lock().released.is_none() {
                        let fresh = Index::build(&s2.root, &c2);
                        if !c2.load(Ordering::Relaxed) && !fresh.is_empty() && s2.hold.lock().released.is_none() {
                            *s2.index.write() = Some(fresh);
                            s2.changed_since_save.store(true, Ordering::Relaxed);
                            save(&s2);
                        }
                    }
                    s2.rescanning.store(false, Ordering::Relaxed);
                });
            }
        }
        let now = crate::usn::query(&slot.root).map(|j| j.next);
        let dirs: Vec<PathBuf> = slot.dirty.lock().drain().collect();
        if !dirs.is_empty() {
            crate::nameindex::refresh_locked(&slot.index, &dirs, cancel);
            slot.changed_since_save.store(true, Ordering::Relaxed);
        }
        if let Some(next) = seen {
            if let Some(ix) = slot.index.write().as_mut() {
                ix.set_journal_next(next);
            }
        }
        seen = now;
        if let Some(period) = rescan_period
            && !slot.rescanning.swap(true, Ordering::Relaxed)
            && last_rescan.elapsed() >= period
        {
            last_rescan = Instant::now();
            let (s2, c2) = (slot.clone(), cancel.clone());
            let _ = std::thread::Builder::new().name("rf-indexer".into()).spawn(move || {
                let fresh = Index::build(&s2.root, &c2);
                if !c2.load(Ordering::Relaxed) && !fresh.is_empty() {
                    log::info!("indexer: {} re-walked, {} entries", s2.root.display(), fresh.live());
                    *s2.index.write() = Some(fresh);
                    s2.changed_since_save.store(true, Ordering::Relaxed);
                    save(&s2);
                }
                s2.rescanning.store(false, Ordering::Relaxed);
            });
        }
        // the position alone every minute (a crash or a shutdown then costs little re-reading),
        // the whole index at most every ten minutes when it changed
        if !slot.changed_since_save.load(Ordering::Relaxed) && last_save.elapsed() > Duration::from_secs(60) {
            save(slot.as_ref());
            last_save = Instant::now();
        } else if last_save.elapsed() > Duration::from_secs(600) {
            save(&slot);
            last_save = Instant::now();
        }
    }
}

/// How long a search waits for an index that is being changed (a refresh swaps it in within milliseconds). Longer means something holds
/// it far too long: the search then answers `None` (the disk is searched instead) rather than hang the search box with it.
const SEARCH_WAIT: Duration = Duration::from_secs(2);

/// Searches the index whose root holds `under`: `None` when no ready index covers it (search
/// the disk then).
pub fn search(pattern: &str, under: &Path, include_hidden: bool, max: usize) -> Option<Vec<PathBuf>> {
    let slot = {
        let g = service().lock();
        let s = g.as_ref()?;
        s.slots.iter().find(|s| under.starts_with(&s.root) || under.to_string_lossy().to_lowercase().starts_with(&s.root.to_string_lossy().to_lowercase())).cloned()?
    };
    if slot.state.load(Ordering::Relaxed) != State::Ready as u8 {
        return None;
    }
    let ix = slot.index.try_read_for(SEARCH_WAIT)?;
    ix.as_ref()?.search(pattern, Some(under), include_hidden, max)
}

/// [`search`] with the best matches first ([`Index::search_ranked`]): `rank` scores a name.
pub fn search_ranked(pattern: &str, under: &Path, include_hidden: bool, max: usize, rank: &(dyn Fn(&str) -> Option<i32> + Sync)) -> Option<Vec<(i32, PathBuf)>> {
    let slot = {
        let g = service().lock();
        let s = g.as_ref()?;
        s.slots.iter().find(|s| under.starts_with(&s.root) || under.to_string_lossy().to_lowercase().starts_with(&s.root.to_string_lossy().to_lowercase())).cloned()?
    };
    if slot.state.load(Ordering::Relaxed) != State::Ready as u8 {
        return None;
    }
    let ix = slot.index.try_read_for(SEARCH_WAIT)?;
    ix.as_ref()?.search_ranked(pattern, Some(under), include_hidden, max, rank)
}

/// (root, state, live entries, bytes in memory) per root.
pub fn status() -> Vec<(PathBuf, State, usize, usize)> {
    let g = service().lock();
    let Some(s) = g.as_ref() else { return Vec::new() };
    s.slots
        .iter()
        .map(|slot| {
            let state = match slot.state.load(Ordering::Relaxed) {
                x if x == State::Ready as u8 => State::Ready,
                x if x == State::Failed as u8 => State::Failed,
                _ => State::Building,
            };
            let (live, mem) = slot.index.try_read().and_then(|i| i.as_ref().map(|i| (i.live(), i.memory()))).unwrap_or((0, 0));
            (slot.root.clone(), state, live, mem)
        })
        .collect()
}

/// The drives worth indexing: local, fixed, NTFS or ReFS. Cloud drives (Google Drive, a
/// mounted share) and removable disks stay out: walking them would download files or wake disks.
pub fn local_roots(hard_drives: bool) -> Vec<PathBuf> {
    crate::drives::list_drives()
        .into_iter()
        .filter(indexed_by_itself)
        // hard drives only when asked for (Settings): walking one is minutes of seeking that can be heard; unknown counts as an SSD
        .filter(|d| hard_drives || crate::drives::seek_penalty(&d.root) != Some(true))
        .map(|d| d.root)
        .collect()
}

/// The mapped network drives worth indexing: reachable SMB shares (a drive whose server did not
/// answer lists with an empty file system and is skipped — indexing it would only fail). There
/// is no change journal over SMB, so these are walked and watched (see [`follow`]).
pub fn network_roots() -> Vec<PathBuf> {
    crate::drives::list_drives()
        .into_iter()
        .filter(|d| d.kind == crate::drives::DriveKind::Network && !d.fs.is_empty())
        .map(|d| d.root)
        .collect()
}

/// The roots of the drive letters the user picked (Settings): every listed letter that is
/// mounted, whatever its kind — a letter asked for by name is indexed even when it is a USB
/// disk or a share. A letter that is not mounted now is left out (and comes back when it is).
pub fn roots_for_letters(letters: &[String]) -> Vec<PathBuf> {
    let want: HashSet<String> = letters
        .iter()
        .filter_map(|s| s.trim().trim_end_matches(':').trim_end_matches('\\').chars().next())
        .map(|c| c.to_ascii_uppercase().to_string())
        .collect();
    if want.is_empty() {
        return Vec::new();
    }
    crate::drives::list_drives()
        .into_iter()
        .filter(|d| want.contains(&d.letter.to_ascii_uppercase().to_string()))
        .map(|d| d.root)
        .collect()
}

/// A fixed, internal drive that is neither NTFS nor ReFS: on a PC that is a virtual cloud drive
/// (Google Drive for desktop mounts as FAT32), not a disk. Listing its folders reads names only,
/// so a walk downloads no file.
fn is_cloud_drive(root: &Path) -> bool {
    crate::drives::list_drives().iter().any(|d| d.root == root && looks_like_cloud(d))
}

/// Whether a drive is indexed without being picked by its letter: an internal fixed disk with NTFS or ReFS.
///
/// NOT AN EXTERNAL DISK (issue 622: "the drive is in use" at every eject). Windows calls a USB hard disk fixed, so it was indexed
/// like an internal one, and the index keeps a handle on the root of every drive it follows (seen on this PC with a handle list:
/// one on each indexed drive's root for as long as rustyfiles runs). A drive with an open handle cannot be ejected. A disk picked
/// by its letter in Settings is still indexed, whatever it is.
fn indexed_by_itself(d: &crate::drives::Drive) -> bool {
    d.kind == crate::drives::DriveKind::Fixed && !d.external && matches!(d.fs.to_ascii_uppercase().as_str(), "NTFS" | "REFS")
}

fn looks_like_cloud(d: &crate::drives::Drive) -> bool {
    d.kind == crate::drives::DriveKind::Fixed && !d.external && !d.fs.is_empty() && !matches!(d.fs.to_ascii_uppercase().as_str(), "NTFS" | "REFS")
}

pub fn running() -> bool {
    service().lock().is_some()
}

/// [`follow`] for a volume with a change journal: once a second the folders it names are listed
/// again ([`Index::catch_up`]). When it can't tell (records dropped while the app was suspended,
/// a reset journal, a flood of changes), the root is walked again.
fn follow_journal(slot: &Slot, cancel: &AtomicBool) {
    let mut last_save = Instant::now();
    let mut unreadable = 0;
    while !cancel.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_secs(1));
        let r = crate::nameindex::catch_up_locked(&slot.index, cancel);
        match r {
            Ok(0) => unreadable = 0,
            Ok(_) => {
                unreadable = 0;
                slot.changed_since_save.store(true, Ordering::Relaxed);
            }
            Err(crate::usn::Gap::Unreadable) if unreadable < 10 => unreadable += 1,
            Err(e) => {
                log::info!("indexer: {}: lost the change journal ({e:?}), walking again", slot.root.display());
                // (the index we have keeps answering searches until then)
                if !wait_until_idle(&slot.root, cancel) {
                    return;
                }
                let fresh = Index::build(&slot.root, cancel);
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                *slot.index.write() = Some(fresh);
                slot.changed_since_save.store(true, Ordering::Relaxed);
                unreadable = 0;
            }
        }
        if !slot.changed_since_save.load(Ordering::Relaxed) && last_save.elapsed() > Duration::from_secs(60) {
            save(slot);
            last_save = Instant::now();
        } else if last_save.elapsed() > Duration::from_secs(600) {
            save(slot);
            last_save = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain_slot(root: &Path, dir: &Path) -> Arc<Slot> {
        Arc::new(Slot {
            root: root.to_path_buf(),
            file: file_for(dir, root),
            index: RwLock::new(None),
            state: AtomicU8::new(State::Ready as u8),
            dirty: Mutex::new(HashSet::new()),
            changed_since_save: AtomicBool::new(false),
            journaled: false,
            network: false,
            cloud: false,
            rescanning: AtomicBool::new(false),
            ignore: dir.to_path_buf(),
            hold: Mutex::new(Hold::default()),
        })
    }

    /// Issue 622: the watcher on a root without a change journal holds the root open; let go of for an eject, the handle is gone.
    #[test]
    fn a_root_let_go_of_for_an_eject_is_no_longer_held_open() {
        let base = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("rf-indexer-release-{}", std::process::id()));
        let (root, dir) = (base.join("root"), base.join("saved"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let slot = plain_slot(&root, &dir);
        slot.hold.lock().watcher = watch(&slot);
        assert!(slot.hold.lock().watcher.is_some(), "a folder of the temp folder can be watched");
        let me = [(std::process::id(), "this test".to_string())];
        let prefix = format!(r"\\?\{}", root.to_string_lossy().trim_start_matches(r"\\?\"));
        let held = || crate::holders::handles_of(&me, &prefix, None).0.iter().any(|l| l.contains("watched or listed"));
        assert!(held(), "the watcher holds the root: {:?}", crate::holders::handles_of(&me, &prefix, None).0);
        // a change is still collected (the watcher's callback reaches the slot)
        std::fs::write(root.join("new.txt"), b"x").unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while slot.dirty.lock().is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!slot.dirty.lock().is_empty(), "a new file marks its folder");
        release(&slot);
        assert!(slot.hold.lock().released.is_some() && slot.hold.lock().watcher.is_none());
        let until = Instant::now() + Duration::from_secs(3);
        while held() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!held(), "the root is let go of: {:?}", crate::holders::handles_of(&me, &prefix, None).0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_root_is_told_from_its_drive_letter() {
        assert!(on_drive(Path::new(r"D:\"), 'd'));
        assert!(on_drive(Path::new(r"d:\photos"), 'D'));
        assert!(!on_drive(Path::new(r"E:\"), 'D'));
        assert!(!on_drive(Path::new(r"\\nas\share"), 'n'));
    }

    fn drive(kind: crate::drives::DriveKind, fs: &str, external: bool) -> crate::drives::Drive {
        crate::drives::Drive { root: PathBuf::from("G:\\"), letter: 'G', label: String::new(), kind, total: 0, free: 0, fs: fs.into(), external, no_media: false }
    }

    /// Google Drive for desktop mounts as a fixed FAT32 volume: it is re-walked now and then. A disk (NTFS, ReFS), a USB stick or
    /// disk, and a share are not: a disk has its journal, and re-walking a USB disk would wake it for nothing.
    #[test]
    fn only_an_internal_fixed_volume_without_ntfs_counts_as_a_cloud_drive() {
        use crate::drives::DriveKind::*;
        assert!(looks_like_cloud(&drive(Fixed, "FAT32", false)));
        assert!(!looks_like_cloud(&drive(Fixed, "NTFS", false)));
        assert!(!looks_like_cloud(&drive(Fixed, "ReFS", false)));
        assert!(!looks_like_cloud(&drive(Fixed, "exFAT", true)));
        assert!(!looks_like_cloud(&drive(Removable, "FAT32", false)));
        assert!(!looks_like_cloud(&drive(Network, "NTFS", false)));
        assert!(!looks_like_cloud(&drive(Fixed, "", false)));
    }

    #[test]
    fn an_external_disk_is_not_indexed_unless_it_is_picked() {
        use crate::drives::DriveKind::*;
        assert!(indexed_by_itself(&drive(Fixed, "NTFS", false)));
        assert!(indexed_by_itself(&drive(Fixed, "ReFS", false)));
        // (issue 622) a USB hard disk: fixed to Windows, and ejected by its user
        assert!(!indexed_by_itself(&drive(Fixed, "NTFS", true)));
        assert!(!indexed_by_itself(&drive(Removable, "NTFS", false)));
        assert!(!indexed_by_itself(&drive(Fixed, "exFAT", false)));
        assert!(!indexed_by_itself(&drive(Network, "NTFS", false)));
    }

    /// A start whose saved index can be caught up from the change journal must get through: it caught up, saved the index and went on
    /// following the drive. (It used to wait for itself for ever.)
    #[test]
    fn a_start_that_catches_up_from_the_journal_saves_and_searches() {
        let dir = std::env::temp_dir().join(format!("rf-indexer-start-{}", std::process::id()));
        let root = dir.join("tree");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        if crate::usn::query(&root).is_none() {
            eprintln!("no change journal on this volume, skipped");
            return;
        }
        std::fs::write(root.join("sub").join("eski.txt"), b"x").unwrap();
        let file = dir.join("tree.rfidx");
        Index::build(&root, &AtomicBool::new(false)).save(&file).unwrap();
        let saved_at = std::fs::metadata(&file).unwrap().modified().unwrap();
        // a change after the save: the start catches up with it from the journal
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(root.join("sub").join("yeni.txt"), b"x").unwrap();
        let slot = Arc::new(Slot {
            root: root.clone(),
            file: file.clone(),
            index: RwLock::new(None),
            state: AtomicU8::new(State::Building as u8),
            dirty: Mutex::new(HashSet::new()),
            changed_since_save: AtomicBool::new(false),
            journaled: true,
            network: false,
            cloud: false,
            rescanning: AtomicBool::new(false),
            ignore: dir.clone(),
            hold: Mutex::new(Hold::default()),
        });
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let (slot, cancel) = (slot.clone(), cancel.clone());
            std::thread::spawn(move || run(slot, cancel));
        }
        let start = Instant::now();
        loop {
            let saved = std::fs::metadata(&file).ok().and_then(|m| m.modified().ok()).is_some_and(|m| m > saved_at);
            let found = slot
                .index
                .try_read_for(Duration::from_millis(100))
                .and_then(|g| g.as_ref().and_then(|ix| ix.search("yeni", None, false, 10)))
                .is_some_and(|hits| !hits.is_empty());
            if saved && found {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "the start did not catch up, save and search in 20 s (saved {saved}, found {found})");
            std::thread::sleep(Duration::from_millis(100));
        }
        cancel.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(1200));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
