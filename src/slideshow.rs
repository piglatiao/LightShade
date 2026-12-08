use crate::config::SlideshowSettings;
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
    let current = current_path.and_then(|path| {
        settings
            .paths
            .iter()
            .position(|p| p.eq_ignore_ascii_case(path))
    });
    let count = settings.paths.len();
    if count == 0 {
        return Vec::new();
    }
    let start = current.map_or(0, |index| (index + 1) % count);
    let mut order: Vec<_> = (0..count).map(|offset| (start + offset) % count).collect();
    if settings.random_order {
        let limit = if current.is_some() {
            count.saturating_sub(1)
        } else {
            count
        };
        for i in (1..limit).rev() {
            *random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            order.swap(i, (*random >> 32) as usize % (i + 1));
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pause_resume_and_manual_reset_respect_remaining_interval() {
        let now = Instant::now();
        let mut clock = Clock::default();
        clock.sync(true, 30, now);
        clock.sync(false, 30, now + Duration::from_secs(10));
        assert!(!clock.due(now + Duration::from_secs(60)));
        clock.sync(true, 30, now + Duration::from_secs(60));
        assert!(!clock.due(now + Duration::from_secs(79)));
        assert!(clock.due(now + Duration::from_secs(80)));
        clock.reset(now + Duration::from_secs(80));
        assert!(!clock.due(now + Duration::from_secs(81)));
        assert!(clock.due(now + Duration::from_secs(110)));
    }
    #[test]
    fn selection_skips_invalid_and_random_order_does_not_repeat_current() {
        let mut settings = SlideshowSettings::default();
        add_paths(
            &mut settings,
            [
                "missing.jpg",
                "good.png",
                "third.bmp",
                "GOOD.PNG",
                "clip.mp4",
            ]
            .map(String::from),
        );
        assert_eq!(settings.paths.len(), 3);
        assert_eq!(
            candidates(&settings, Some("missing.jpg"), &mut 7),
            [1, 2, 0]
        );
        settings.random_order = true;
        for seed in 0..30 {
            let order = candidates(&settings, Some("good.png"), &mut seed.clone());
            assert_ne!(order[0], 1);
            assert_eq!(order[2], 1);
            let mut sorted = order;
            sorted.sort();
            assert_eq!(sorted, [0, 1, 2]);
        }
    }
    #[test]
    fn playlist_and_position_round_trip() {
        let mut settings = SlideshowSettings::default();
        add_paths(&mut settings, ["中文.jpg", "b.png"].map(String::from));
        settings.current_index = 1;
        settings.running = true;
        settings.interval_seconds = 17;
        let restored: SlideshowSettings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored, settings);
        assert_eq!(candidates(&restored, Some("b.png"), &mut 1)[0], 0);
    }
}
