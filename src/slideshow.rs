use crate::config::{MediaEntry, MediaKind, SlideshowSettings};
use std::{
    path::Path,
    time::{Duration, Instant},
};
pub const MIN_INTERVAL: u64 = 5;
pub const MAX_INTERVAL: u64 = 86_400;
pub fn is_image(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        ["jpg", "jpeg", "png", "bmp"]
            .iter()
            .any(|kind| ext.eq_ignore_ascii_case(kind))
    })
}
pub fn add_paths(settings: &mut SlideshowSettings, paths: impl IntoIterator<Item = String>) {
    for path in paths {
        if is_image(Path::new(&path))
            && !settings
                .paths
                .iter()
                .any(|old| old.eq_ignore_ascii_case(&path))
        {
            settings.paths.push(path);
        }
    }
}
pub fn candidates(
    settings: &SlideshowSettings,
    current_path: Option<&str>,
    random: &mut u64,
) -> Vec<usize> {
    let entries: Vec<_> = settings
        .paths
        .iter()
        .map(|path| MediaEntry {
            path: path.clone(),
            kind: MediaKind::Image,
        })
        .collect();
    next_candidates(
        &entries,
        current_path.map(Path::new),
        settings.random_order,
        random,
    )
}

/// Return indices into the original slice, even when it contains rejected media.
/// File existence/decoding is checked by the caller immediately before applying.
pub fn next_candidates(
    entries: &[MediaEntry],
    current: Option<&Path>,
    random: bool,
    seed: &mut u64,
) -> Vec<usize> {
    let eligible: Vec<_> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == MediaKind::Image && is_image(Path::new(&entry.path)))
        .map(|(index, _)| index)
        .collect();
    if eligible.is_empty() {
        return Vec::new();
    }
    let current = current.and_then(|path| {
        let path = path.to_string_lossy();
        eligible
            .iter()
            .position(|&index| entries[index].path.eq_ignore_ascii_case(&path))
    });
    let start = current.map_or(0, |index| (index + 1) % eligible.len());
    let mut order: Vec<_> = (0..eligible.len())
        .map(|offset| eligible[(start + offset) % eligible.len()])
        .collect();
    if random {
        // With alternatives available, random mode never repeats the current image.
        if current.is_some() && order.len() > 1 {
            order.pop();
        }
        for i in (1..order.len()).rev() {
            *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            order.swap(i, (*seed >> 32) as usize % (i + 1));
        }
    }
    order
}

pub struct Clock {
    deadline: Option<Instant>,
    remaining: Duration,
    interval: Duration,
}
impl Default for Clock {
    fn default() -> Self {
        Self {
            deadline: None,
            remaining: Duration::from_secs(300),
            interval: Duration::from_secs(300),
        }
    }
}
impl Clock {
    pub fn sync(&mut self, active: bool, seconds: u64, now: Instant) {
        let interval = Duration::from_secs(seconds.clamp(MIN_INTERVAL, MAX_INTERVAL));
        if self.interval != interval {
            self.interval = interval;
            self.reset(now);
        }
        match (active, self.deadline) {
            (true, None) => self.deadline = now.checked_add(self.remaining),
            (false, Some(deadline)) => {
                self.remaining = deadline.saturating_duration_since(now);
                self.deadline = None;
            }
            _ => {}
        }
    }
    pub fn due(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }
    pub fn reset(&mut self, now: Instant) {
        self.remaining = self.interval;
        if self.deadline.is_some() {
            self.deadline = now.checked_add(self.interval);
        }
    }
}
