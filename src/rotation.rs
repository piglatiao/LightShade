//! Image-only rotation state. The application owns wallpaper application and persistence.
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use crate::{
    config::{FolderSource, MediaEntry, MediaKind, Settings, SlideshowScope},
    folder::{self, ScanLimits, ScanPurpose, ScanResult},
    slideshow::{self, Clock},
};

pub const REFRESH_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RotationTarget {
    All,
    Monitor(String),
}

/// Reasons are independent: clearing a lock/video reason never resumes a manual pause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PauseReason {
    Manual,
    Video,
    Locked,
    Fullscreen,
    Disconnected,
    InactiveScope,
    NoCandidates,
    ScanError,
    ApplyError,
}

#[derive(Clone, Debug, Default)]
pub struct SourceSnapshot {
    pub entries: Vec<MediaEntry>,
    pub scanned_at: Option<Instant>,
    pub skipped: u32,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Source {
    Manual(Vec<String>),
    Folder(FolderSource),
}

pub struct RotationRuntime {
    pub snapshot: SourceSnapshot,
    pub current_path: Option<String>,
    pub invalid: Vec<String>,
    pub pause_reasons: HashSet<PauseReason>,
    pub last_error: Option<String>,
    pub interval_seconds: u64,
    pub random_order: bool,
    pub running: bool,
    clock: Clock,
    source: Source,
    configured_path: Option<String>,
    generation: u64,
    scanning: Option<u64>,
    last_attempt: Option<Instant>,
    refresh_pending: bool,
    visited: HashSet<String>,
    seed: u64,
}

impl RotationRuntime {
    fn new(seed: u64) -> Self {
        Self {
            snapshot: SourceSnapshot::default(),
            current_path: None,
            invalid: Vec::new(),
            pause_reasons: HashSet::new(),
            last_error: None,
            interval_seconds: 300,
            random_order: false,
            running: false,
            clock: Clock::default(),
            source: Source::Manual(Vec::new()),
            configured_path: None,
            generation: 0,
            scanning: None,
            last_attempt: None,
            refresh_pending: false,
            visited: HashSet::new(),
            seed,
        }
    }

    pub fn active(&self) -> bool {
        self.running && self.pause_reasons.is_empty() && !self.snapshot.entries.is_empty()
    }

    pub fn needs_initial_image(&self) -> bool {
        self.active()
            && self
                .current_path
                .as_ref()
                .is_none_or(|path| self.current_index().is_none() || !Path::new(path).is_file())
    }

    pub fn scanning(&self) -> bool {
        self.scanning.is_some()
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current_path.as_ref().and_then(|path| {
            self.snapshot
                .entries
                .iter()
                .position(|entry| entry.path.eq_ignore_ascii_case(path))
        })
    }

    fn sync_clock(&mut self, now: Instant) {
        self.clock.sync(self.active(), self.interval_seconds, now);
    }

    fn reason(&mut self, reason: PauseReason, paused: bool) {
        if paused {
            self.pause_reasons.insert(reason);
        } else {
            self.pause_reasons.remove(&reason);
        }
    }

    fn configure(
        &mut self,
        paths: &[String],
        folder: Option<&FolderSource>,
        interval: u64,
        random: bool,
        running: bool,
        last_path: Option<&str>,
        now: Instant,
    ) {
        let source = folder.map_or_else(
            || Source::Manual(paths.to_vec()),
            |f| Source::Folder(f.clone()),
        );
        if self.source != source {
            self.source = source;
            self.generation = self.generation.wrapping_add(1);
            self.snapshot = SourceSnapshot::default();
            self.invalid.clear();
            self.visited.clear();
            self.last_error = None;
            self.last_attempt = None;
            self.reason(PauseReason::ScanError, false);
            self.reason(PauseReason::ApplyError, false);
            self.refresh_pending = matches!(self.source, Source::Folder(_));
            if let Source::Manual(paths) = &self.source {
                self.snapshot.entries =
                    image_entries(paths.iter().cloned().map(|path| MediaEntry {
                        path,
                        kind: MediaKind::Image,
                    }));
            }
            self.reason(PauseReason::NoCandidates, self.snapshot.entries.is_empty());
            self.clock.reset(now);
        }
        if self.snapshot.entries.is_empty() {
            self.reason(PauseReason::NoCandidates, true);
        }
        // A transition to running is an explicit Start action. Other pause reasons survive.
        if running && !self.running {
            self.reason(PauseReason::Manual, false);
            self.reason(PauseReason::ApplyError, false);
        } else if !running {
            self.reason(PauseReason::Manual, true);
        }
        self.running = running;
        self.interval_seconds = interval.clamp(slideshow::MIN_INTERVAL, slideshow::MAX_INTERVAL);
        self.random_order = random;
        if self.configured_path.as_deref() != last_path {
            self.configured_path = last_path.map(str::to_owned);
            self.current_path = self.configured_path.clone();
        }
        self.sync_clock(now);
    }
}

struct ScanCompleted {
    target: RotationTarget,
    generation: u64,
    result: ScanResult,
}

pub struct RotationEngine {
    runtimes: HashMap<RotationTarget, RotationRuntime>,
    sender: Sender<ScanCompleted>,
    receiver: Receiver<ScanCompleted>,
    next_seed: u64,
}

impl Default for RotationEngine {
    fn default() -> Self {
        Self::new(0x4c69_6768_7453_6861)
    }
}

impl RotationEngine {
    pub fn new(seed: u64) -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            runtimes: HashMap::new(),
            sender,
            receiver,
            next_seed: seed,
        }
    }

    pub fn runtime(&self, target: &RotationTarget) -> Option<&RotationRuntime> {
        self.runtimes.get(target)
    }

    pub fn runtimes(&self) -> impl Iterator<Item = (&RotationTarget, &RotationRuntime)> {
        self.runtimes.iter()
    }

    fn ensure(&mut self, target: RotationTarget) -> &mut RotationRuntime {
        self.next_seed = self
            .next_seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1);
        self.runtimes
            .entry(target)
            .or_insert_with(|| RotationRuntime::new(self.next_seed))
    }

    /// Call after configuration/topology changes, or before each timer tick. No settings are written.
    /// Unconfigured monitors inherit the global source, interval, order and running preference.
    pub fn sync(&mut self, settings: &Settings, connected: &[String], now: Instant) {
        let global = &settings.slideshow;
        let all = self.ensure(RotationTarget::All);
        all.configure(
            &global.paths,
            global.folder.as_ref(),
            global.interval_seconds,
            global.random_order,
            global.running,
            global.last_path.as_deref(),
            now,
        );
        all.reason(
            PauseReason::InactiveScope,
            global.scope != SlideshowScope::AllScreens,
        );
        all.reason(PauseReason::Disconnected, connected.is_empty());
        all.sync_clock(now);

        let mut ids: HashSet<String> = connected.iter().cloned().collect();
        ids.extend(
            settings
                .monitor_assignments
                .iter()
                .filter(|a| a.rotation.is_some())
                .map(|a| a.id.clone()),
        );
        ids.extend(self.runtimes.keys().filter_map(|target| match target {
            RotationTarget::Monitor(id) => Some(id.clone()),
            RotationTarget::All => None,
        }));
        for id in ids {
            let config = settings
                .monitor_assignments
                .iter()
                .find(|a| a.id == id)
                .and_then(|a| a.rotation.as_ref());
            let runtime = self.ensure(RotationTarget::Monitor(id.clone()));
            if let Some(config) = config {
                runtime.configure(
                    &config.paths,
                    config.folder.as_ref(),
                    config.interval_seconds.unwrap_or(global.interval_seconds),
                    config.random_order,
                    config.running,
                    config.last_path.as_deref(),
                    now,
                );
            } else {
                runtime.configure(
                    &global.paths,
                    global.folder.as_ref(),
                    global.interval_seconds,
                    global.random_order,
                    global.running,
                    global.last_path.as_deref(),
                    now,
                );
            }
            runtime.reason(
                PauseReason::InactiveScope,
                global.scope != SlideshowScope::PerMonitor,
            );
            runtime.reason(PauseReason::Disconnected, !connected.contains(&id));
            runtime.sync_clock(now);
        }
        self.dispatch_pending(now);
    }

    /// Consume worker completions and start due refreshes. Returned targets need UI status refresh.
    /// A failed scan never overwrites the last successful snapshot or the current image.
    pub fn poll(&mut self, now: Instant) -> Vec<RotationTarget> {
        let completed: Vec<_> = self.receiver.try_iter().collect();
        let mut changed = Vec::new();
        for completed in completed {
            let Some(runtime) = self.runtimes.get_mut(&completed.target) else {
                continue;
            };
            if runtime.scanning == Some(completed.generation) {
                runtime.scanning = None;
            }
            if runtime.generation != completed.generation {
                continue;
            }
            match completed.result.error {
                Some(error) => {
                    runtime.last_error = Some(error);
                    runtime.reason(PauseReason::ScanError, true);
                }
                None => {
                    let entries = image_entries(completed.result.entries);
                    // Unchanged collections preserve the current image, visited set and clock.
                    if runtime.snapshot.entries != entries {
                        runtime.snapshot.entries = entries;
                        runtime.invalid.clear();
                        runtime.visited.clear();
                    }
                    runtime.snapshot.scanned_at = Some(now);
                    runtime.snapshot.skipped = completed.result.skipped;
                    runtime.snapshot.truncated = completed.result.truncated;
                    runtime.last_error = runtime
                        .snapshot
                        .entries
                        .is_empty()
                        .then(|| "没有可用图片".into());
                    runtime.reason(PauseReason::ScanError, false);
                    runtime.reason(
                        PauseReason::NoCandidates,
                        runtime.snapshot.entries.is_empty(),
                    );
                    runtime.reason(PauseReason::ApplyError, false);
                }
            }
            runtime.sync_clock(now);
            changed.push(completed.target);
        }
        self.dispatch_pending(now);
        changed
    }

    fn dispatch_pending(&mut self, now: Instant) {
        let targets: Vec<_> = self
            .runtimes
            .iter()
            .filter(|(_, runtime)| {
                !runtime.pause_reasons.contains(&PauseReason::InactiveScope)
                    && !runtime.pause_reasons.contains(&PauseReason::Disconnected)
                    && (runtime.refresh_pending
                        || (runtime.running
                            && runtime.last_attempt.is_none_or(|last| {
                                now.saturating_duration_since(last) >= REFRESH_INTERVAL
                            })))
            })
            .map(|(target, _)| target.clone())
            .collect();
        for target in targets {
            self.refresh(&target, now);
        }
    }

    /// Explicit refresh also works for a paused/inactive target. An in-flight scan is not duplicated.
    pub fn refresh(&mut self, target: &RotationTarget, now: Instant) -> bool {
        let Some(runtime) = self.runtimes.get_mut(target) else {
            return false;
        };
        let Source::Folder(source) = &runtime.source else {
            return false;
        };
        if runtime.scanning.is_some() {
            return false;
        }
        let source = source.clone();
        let generation = runtime.generation;
        let target = target.clone();
        let sender = self.sender.clone();
        runtime.scanning = Some(generation);
        runtime.last_attempt = Some(now);
        runtime.refresh_pending = false;
        let spawn = thread::Builder::new()
            .name("image-rotation-scan".into())
            .spawn(move || {
                let result =
                    folder::scan(&source, ScanPurpose::ImageSlideshow, ScanLimits::default());
                let _ = sender.send(ScanCompleted {
                    target,
                    generation,
                    result,
                });
            });
        if let Err(error) = spawn {
            runtime.scanning = None;
            runtime.last_error = Some(format!("无法启动图片扫描：{error}"));
            runtime.reason(PauseReason::ScanError, true);
            runtime.sync_clock(now);
            return false;
        }
        true
    }

    pub fn due(&self, now: Instant) -> Vec<RotationTarget> {
        self.runtimes
            .iter()
            .filter(|(_, r)| r.active() && r.clock.due(now))
            .map(|(target, _)| target.clone())
            .collect()
    }

    /// Tray Next uses this list; the rotation window passes its selected target directly.
    pub fn running_targets(&self) -> Vec<RotationTarget> {
        self.runtimes
            .iter()
            .filter(|(_, r)| r.active())
            .map(|(target, _)| target.clone())
            .collect()
    }

    /// Manual Next may advance a manually paused target without resuming its clock.
    /// main must recheck the extension/existence immediately before wallpaper application.
    pub fn next_candidates(&mut self, target: &RotationTarget, now: Instant) -> Vec<MediaEntry> {
        let Some(runtime) = self.runtimes.get_mut(target) else {
            return Vec::new();
        };
        if [
            PauseReason::InactiveScope,
            PauseReason::Disconnected,
            PauseReason::ScanError,
        ]
        .iter()
        .any(|reason| runtime.pause_reasons.contains(reason))
        {
            return Vec::new();
        }
        let mut available = Vec::new();
        for entry in &runtime.snapshot.entries {
            if entry.kind != MediaKind::Image || !slideshow::is_image(Path::new(&entry.path)) {
                continue;
            }
            if Path::new(&entry.path).is_file() {
                available.push(entry.clone());
            } else {
                record_invalid(&mut runtime.invalid, &entry.path);
            }
        }
        // Filter missing files before ordering: one surviving image remains a valid singleton.
        let order = slideshow::next_candidates(
            &available,
            runtime.current_path.as_deref().map(Path::new),
            runtime.random_order,
            &mut runtime.seed,
        );
        let candidates: Vec<_> = order
            .into_iter()
            .map(|index| available[index].clone())
            .collect();
        if candidates.is_empty() && !runtime.scanning() {
            runtime.reason(PauseReason::NoCandidates, true);
            runtime.last_error = Some("没有可用图片".into());
            runtime.sync_clock(now);
        }
        candidates
    }

    /// Only call after successful image application. Returns false for paths outside this snapshot.
    pub fn applied(&mut self, target: &RotationTarget, path: &str, now: Instant) -> bool {
        let Some(runtime) = self.runtimes.get_mut(target) else {
            return false;
        };
        if !slideshow::is_image(Path::new(path))
            || !runtime
                .snapshot
                .entries
                .iter()
                .any(|entry| entry.path.eq_ignore_ascii_case(path))
        {
            return false;
        }
        runtime.current_path = Some(path.to_owned());
        runtime
            .invalid
            .retain(|old| !old.eq_ignore_ascii_case(path));
        runtime.last_error = None;
        runtime.reason(PauseReason::NoCandidates, false);
        runtime.reason(PauseReason::ApplyError, false);
        runtime.visited.insert(path.to_lowercase());
        // Deleted/undecodable files also count as visited so they cannot prevent a round refresh.
        let round_finished = runtime.snapshot.entries.iter().all(|entry| {
            runtime.visited.contains(&entry.path.to_lowercase())
                || runtime
                    .invalid
                    .iter()
                    .any(|path| path.eq_ignore_ascii_case(&entry.path))
        });
        if round_finished {
            runtime.visited.clear();
        }
        runtime.clock.reset(now);
        runtime.sync_clock(now);
        if round_finished {
            self.refresh(target, now);
        }
        true
    }

    pub fn failed(&mut self, target: &RotationTarget, path: &str) {
        if let Some(runtime) = self.runtimes.get_mut(target) {
            if slideshow::is_image(Path::new(path)) {
                record_invalid(&mut runtime.invalid, path);
            }
        }
    }

    /// All candidate applications failed. The current image and manual pause remain untouched.
    pub fn exhausted(&mut self, target: &RotationTarget, now: Instant) {
        if let Some(runtime) = self.runtimes.get_mut(target) {
            // An initial asynchronous scan is not an empty source or an application failure.
            if runtime.scanning() && runtime.snapshot.entries.is_empty() {
                return;
            }
            runtime.reason(PauseReason::ApplyError, true);
            runtime
                .last_error
                .get_or_insert_with(|| "没有可用图片，或图片无法解码".into());
            runtime.sync_clock(now);
        }
    }

    pub fn set_pause(
        &mut self,
        target: &RotationTarget,
        reason: PauseReason,
        paused: bool,
        now: Instant,
    ) {
        if let Some(runtime) = self.runtimes.get_mut(target) {
            runtime.reason(reason, paused);
            runtime.sync_clock(now);
        }
    }
}

fn image_entries(entries: impl IntoIterator<Item = MediaEntry>) -> Vec<MediaEntry> {
    let mut seen = HashSet::new();
    entries
        .into_iter()
        .filter(|entry| {
            entry.kind == MediaKind::Image
                && slideshow::is_image(Path::new(&entry.path))
                && seen.insert(entry.path.to_lowercase())
        })
        .collect()
}

fn record_invalid(invalid: &mut Vec<String>, path: &str) {
    if !invalid.iter().any(|old| old.eq_ignore_ascii_case(path)) {
        invalid.push(path.to_owned());
    }
}
