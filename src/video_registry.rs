use crate::{
    config::{VideoSettings, VideoTarget},
    monitors::Monitor,
    playback_state::{self, State},
    video,
    video_failure::FailureDisposition,
    video_group::Playback,
};
use std::{
    cell::Cell,
    path::PathBuf,
    time::{Duration, Instant},
};
use windows::{
    Win32::Foundation::HWND,
    core::{Error, Result},
};

pub struct VideoSlot {
    pub monitor: String,
    pub path: PathBuf,
    pub settings: VideoSettings,
    playback: Option<Playback>,
    manual: bool,
    ended: bool,
    failed: bool,
    bounds: (i32, i32, i32, i32),
    retry_at: Instant,
    attempts: u8,
}
struct PendingSlot {
    monitor: String,
    playback: Playback,
    bounds: (i32, i32, i32, i32),
    manual: bool,
    ended: bool,
}
struct PendingVideo {
    slots: Vec<PendingSlot>,
    path: PathBuf,
    settings: VideoSettings,
    started: Instant,
    restoring: bool,
    report: bool,
}
pub struct Commit {
    pub monitors: Vec<String>,
    pub path: PathBuf,
    pub settings: VideoSettings,
    pub monitor_settings: Vec<(String, VideoSettings)>,
    pub restoring: bool,
    pub report: bool,
}
#[derive(Default)]
pub struct VideoRegistry {
    slots: Vec<VideoSlot>,
    pending: Vec<PendingVideo>,
    audio_route: Cell<Option<(usize, u8)>>,
    audio_dirty: Cell<bool>,
}
fn bounds(m: &Monitor) -> (i32, i32, i32, i32) {
    (m.bounds.left, m.bounds.top, m.bounds.right, m.bounds.bottom)
}
impl VideoRegistry {
    pub fn occupies(&self, monitor: Option<&str>) -> bool {
        monitor.map_or_else(
            || self.has_video(),
            |id| {
                self.slots.iter().any(|s| s.monitor == id)
                    || self
                        .pending
                        .iter()
                        .any(|p| p.slots.iter().any(|s| s.monitor == id))
            },
        )
    }
    pub fn restore_record(
        &mut self,
        monitor: String,
        path: PathBuf,
        settings: VideoSettings,
        connected: &[Monitor],
    ) {
        if self.slots.iter().any(|s| s.monitor == monitor) {
            return;
        }
        let rectangle = connected
            .iter()
            .find(|m| m.id == monitor)
            .map(bounds)
            .unwrap_or((0, 0, 0, 0));
        self.slots.push(VideoSlot {
            monitor,
            path,
            settings,
            playback: None,
            manual: false,
            ended: false,
            failed: false,
            bounds: rectangle,
            retry_at: Instant::now(),
            attempts: 0,
        });
    }
    pub fn has_video(&self) -> bool {
        !self.slots.is_empty() || !self.pending.is_empty()
    }
    pub fn loading(&self) -> bool {
        !self.pending.is_empty()
    }
    pub fn manually_paused(&self) -> bool {
        self.has_video()
            && self
                .slots
                .iter()
                .map(|s| s.manual)
                .chain(
                    self.pending
                        .iter()
                        .flat_map(|p| p.slots.iter().map(|s| s.manual)),
                )
                .all(|manual| manual)
    }
    pub fn state(&self, locked: bool, fullscreen: impl Fn(&str) -> bool) -> State {
        if self.loading() {
            return State::Loading;
        }
        self.slots
            .iter()
            .map(|s| {
                if s.failed {
                    State::Failed
                } else {
                    playback_state::state(
                        s.manual,
                        locked,
                        fullscreen(&s.monitor),
                        s.ended,
                        &s.settings,
                    )
                }
            })
            .min_by_key(|s| match s {
                State::Playing => 0,
                State::Failed => 1,
                State::Manual => 2,
                State::Locked => 3,
                State::Fullscreen => 4,
                _ => 5,
            })
            .unwrap_or(State::Inactive)
    }
    pub fn clear(&mut self, monitor: Option<&str>) {
        self.slots
            .retain(|s| monitor.is_some_and(|id| id != s.monitor));
        // A pending all-screen transaction cannot commit a partial result after a manual image.
        self.pending
            .retain(|p| monitor.is_some_and(|id| !p.slots.iter().any(|s| s.monitor == id)));
    }
    pub fn report_pending(&mut self) {
        if let Some(p) = self.pending.last_mut() {
            p.report = true;
        }
    }
    pub fn stage(
        &mut self,
        owner: HWND,
        path: PathBuf,
        settings: VideoSettings,
        connected: &[Monitor],
        restoring: bool,
    ) -> Result<Option<Commit>> {
        video::validate(&path)?;
        let (targets, _) = crate::video_group::targets(connected, &settings.target, false)?;
        let ids: Vec<_> = targets.iter().map(|m| m.id.clone()).collect();
        // Changing volume/layout for the same live video does not recreate Media Engines.
        if !restoring
            && ids.iter().all(|id| {
                self.slots.iter().any(|s| {
                    &s.monitor == id
                        && s.path == path
                        && !s.failed
                        && !(s.ended && settings.loop_playback)
                        && s.playback.as_ref().is_some_and(|p| p.alive())
                })
            })
        {
            self.audio_dirty.set(true);
            for id in &ids {
                let s = self.slots.iter().find(|s| &s.monitor == id).unwrap();
                let mut muted = settings.clone();
                muted.mute = true;
                if let Err(error) = s.playback.as_ref().unwrap().configure_settings(&muted) {
                    for old in self.slots.iter().filter(|s| ids.contains(&s.monitor)) {
                        let mut previous = old.settings.clone();
                        previous.mute = true;
                        let _ = old.playback.as_ref().unwrap().configure_settings(&previous);
                    }
                    return Err(error);
                }
            }
            let monitor_settings: Vec<(String, VideoSettings)> = self
                .slots
                .iter()
                .filter(|slot| ids.contains(&slot.monitor))
                .filter_map(|slot| slot.playback.as_ref())
                .flat_map(|playback| playback.settings_by_monitor(&settings))
                .collect();
            self.pending
                .retain(|p| !p.slots.iter().any(|s| ids.contains(&s.monitor)));
            for s in self.slots.iter_mut().filter(|s| ids.contains(&s.monitor)) {
                if let Some((_, actual)) = monitor_settings
                    .iter()
                    .find(|(monitor, _)| monitor == &s.monitor)
                {
                    s.settings = actual.clone();
                }
            }
            return Ok(Some(Commit {
                monitors: ids,
                path,
                settings,
                monitor_settings,
                restoring,
                report: false,
            }));
        }
        let mut slots = Vec::new();
        for monitor in targets {
            let old = self.slots.iter().find(|s| s.monitor == monitor.id);
            let mut muted = settings.clone();
            muted.target = VideoTarget::Monitor(monitor.id.clone());
            muted.mute = true;
            let (playback, _) = Playback::new(owner, &path, &muted, connected, false)?;
            slots.push(PendingSlot {
                monitor: monitor.id.clone(),
                playback,
                bounds: bounds(monitor),
                manual: restoring && old.is_some_and(|s| s.manual),
                ended: restoring && old.is_some_and(|s| s.ended),
            });
        }
        // Creating every replacement succeeded; only now cancel overlapping pending work.
        self.pending
            .retain(|p| !p.slots.iter().any(|s| ids.contains(&s.monitor)));
        self.pending.push(PendingVideo {
            slots,
            path,
            settings,
            started: Instant::now(),
            restoring,
            report: false,
        });
        Ok(None)
    }
    pub fn ready(
        &mut self,
        id: usize,
        locked: bool,
        fullscreen: impl Fn(&str) -> bool,
    ) -> Result<Option<Commit>> {
        let Some(index) = self
            .pending
            .iter()
            .position(|p| p.slots.iter().any(|s| s.playback.contains(id)))
        else {
            return Ok(None);
        };
        let pending = &mut self.pending[index];
        for s in &mut pending.slots {
            if s.playback.contains(id) {
                s.playback.mark_ready(id)?;
            }
        }
        if !pending.slots.iter().all(|s| s.playback.ready) {
            return Ok(None);
        }
        for s in &mut pending.slots {
            s.playback.ended = s.ended;
            let pause = playback_state::state(
                s.manual,
                locked,
                fullscreen(&s.monitor),
                s.ended,
                &pending.settings,
            )
            .should_pause();
            s.playback.set_paused(pause)?;
            s.playback.show()?;
        }
        let monitor_settings = pending
            .slots
            .iter()
            .flat_map(|slot| slot.playback.settings_by_monitor(&pending.settings))
            .collect::<Vec<_>>();
        let pending = self.pending.remove(index);
        let ids: Vec<_> = pending.slots.iter().map(|s| s.monitor.clone()).collect();
        self.slots.retain(|s| !ids.contains(&s.monitor));
        for s in pending.slots {
            let settings = monitor_settings
                .iter()
                .find(|(id, _)| id == &s.monitor)
                .map(|(_, settings)| settings.clone())
                .unwrap_or_else(|| pending.settings.clone());
            self.slots.push(VideoSlot {
                monitor: s.monitor,
                path: pending.path.clone(),
                settings,
                playback: Some(s.playback),
                manual: s.manual,
                ended: s.ended,
                failed: false,
                bounds: s.bounds,
                retry_at: Instant::now(),
                attempts: 0,
            });
        }
        Ok(Some(Commit {
            monitors: ids,
            path: pending.path,
            settings: pending.settings,
            monitor_settings,
            restoring: pending.restoring,
            report: pending.report,
        }))
    }
    /// 标记媒体失败，并说明是否应当提示用户或等待重试。
    pub fn fail(&mut self, id: usize) -> Option<FailureDisposition> {
        if let Some(i) = self
            .pending
            .iter()
            .position(|p| p.slots.iter().any(|s| s.playback.contains(id)))
        {
            let pending = self.pending.remove(i);
            let mut retrying = false;
            if pending.restoring {
                for s in self
                    .slots
                    .iter_mut()
                    .filter(|s| pending.slots.iter().any(|p| p.monitor == s.monitor))
                {
                    s.attempts = s.attempts.saturating_add(1);
                    s.failed = s.attempts >= 5;
                    s.retry_at = Instant::now() + Duration::from_secs(2);
                    retrying |= !s.failed;
                }
            }
            return Some(if pending.report {
                FailureDisposition::Report
            } else if retrying {
                FailureDisposition::Retrying
            } else {
                FailureDisposition::Failed
            });
        }
        if let Some(s) = self
            .slots
            .iter_mut()
            .find(|s| s.playback.as_ref().is_some_and(|p| p.contains(id)))
        {
            if let Some(p) = &mut s.playback {
                let _ = p.set_paused(true);
                let _ = p.mute_all();
            }
            s.failed = true;
            return Some(FailureDisposition::Failed);
        }
        None // Events from replaced players never affect new slots.
    }
    pub fn ended(&mut self, id: usize) {
        if let Some(s) = self
            .slots
            .iter_mut()
            .find(|s| s.playback.as_ref().is_some_and(|p| p.contains(id)))
        {
            if !s.settings.loop_playback {
                s.ended = true;
                if let Some(p) = &mut s.playback {
                    p.mark_ended(id);
                }
            }
        }
    }
    pub fn toggle(&mut self) {
        let pause = !self.manually_paused();
        for s in &mut self.slots {
            if s.failed {
                s.failed = false;
                s.attempts = 0;
                s.playback = None;
                s.retry_at = Instant::now();
            }
            if s.ended {
                if let Some(p) = &mut s.playback {
                    if p.restart().is_err() {
                        s.failed = true;
                    }
                }
                s.ended = false;
                s.manual = false;
            } else {
                s.manual = pause;
            }
        }
        for pending in &mut self.pending {
            for slot in &mut pending.slots {
                if pending.restoring {
                    if let Some(active) = self
                        .slots
                        .iter()
                        .find(|active| active.monitor == slot.monitor)
                    {
                        slot.manual = active.manual;
                        slot.ended = active.ended;
                    }
                } else {
                    slot.manual = pause;
                }
            }
        }
    }
    pub fn policies(&mut self, fullscreen: bool, lock: bool) {
        for s in &mut self.slots {
            s.settings.pause_on_fullscreen = fullscreen;
            s.settings.pause_on_lock = lock;
        }
        for p in &mut self.pending {
            p.settings.pause_on_fullscreen = fullscreen;
            p.settings.pause_on_lock = lock;
        }
    }
    pub fn topology(&mut self, connected: &[Monitor], shell: bool) {
        self.pending.retain(|p| {
            !shell
                && p.slots.iter().all(|s| {
                    connected
                        .iter()
                        .any(|m| m.id == s.monitor && bounds(m) == s.bounds)
                })
        });
        for s in &mut self.slots {
            let changed = connected
                .iter()
                .find(|m| m.id == s.monitor)
                .is_none_or(|m| bounds(m) != s.bounds);
            if shell || changed {
                s.playback = None;
                s.failed = false;
                s.attempts = 0;
                s.retry_at = Instant::now() + Duration::from_millis(500);
            }
        }
    }
    pub fn tick(
        &mut self,
        owner: HWND,
        connected: &[Monitor],
        locked: bool,
        fullscreen: impl Fn(&str) -> bool,
    ) -> Vec<Error> {
        let mut errors = Vec::new();
        let mut rebuild = Vec::new();
        for s in &mut self.slots {
            if !connected.iter().any(|m| m.id == s.monitor) {
                s.playback = None;
                continue;
            }
            if s.failed {
                continue;
            }
            if let Some(p) = &mut s.playback {
                if !p.alive() {
                    s.playback = None;
                } else {
                    let pause = playback_state::state(
                        s.manual,
                        locked,
                        fullscreen(&s.monitor),
                        s.ended,
                        &s.settings,
                    )
                    .should_pause();
                    if p.paused != pause {
                        if let Err(e) = p.set_paused(pause) {
                            s.failed = true;
                            let _ = p.mute_all();
                            errors.push(e);
                        }
                    }
                    continue;
                }
            }
            if Instant::now() >= s.retry_at
                && !self
                    .pending
                    .iter()
                    .any(|p| p.slots.iter().any(|p| p.monitor == s.monitor))
            {
                rebuild.push((s.monitor.clone(), s.path.clone(), s.settings.clone()));
            }
        }
        for (id, path, settings) in rebuild {
            if let Err(e) = self.stage(owner, path, settings, connected, true) {
                if let Some(s) = self.slots.iter_mut().find(|s| s.monitor == id) {
                    s.attempts = s.attempts.saturating_add(1);
                    s.failed = s.attempts >= 5;
                    s.retry_at = Instant::now() + Duration::from_secs(2);
                    if s.failed {
                        errors.push(e);
                    }
                }
            }
        }
        errors
    }
    pub fn timed_out(&self) -> Vec<usize> {
        self.pending
            .iter()
            .filter(|p| p.started.elapsed() > Duration::from_secs(30))
            .filter_map(|p| p.slots.first().map(|s| s.playback.id()))
            .collect()
    }
    /// 音轨或音量变化时切换输出，全部静音成功后才启用目标音轨。
    pub fn audio(&self, connected: &[Monitor], preferred: Option<&str>) -> Result<()> {
        let eligible = |s: &&VideoSlot| {
            !s.failed
                && !s.settings.mute
                && s.playback
                    .as_ref()
                    .is_some_and(|p| p.ready && !p.paused && !p.ended)
        };
        let selected = preferred
            .and_then(|id| self.slots.iter().filter(eligible).find(|s| s.monitor == id))
            .or_else(|| {
                connected.iter().find_map(|m| {
                    self.slots
                        .iter()
                        .filter(eligible)
                        .find(|s| s.monitor == m.id)
                })
            });
        let route = selected.and_then(|slot| {
            slot.playback
                .as_ref()
                .map(|playback| (playback.id(), slot.settings.volume))
        });
        if !self.audio_dirty.get() && self.audio_route.get() == route {
            return Ok(());
        }
        self.audio_dirty.set(true);
        let mut failure = None;
        for s in &self.slots {
            if let Some(p) = &s.playback {
                if let Err(e) = p.mute_all() {
                    failure.get_or_insert(e);
                }
            }
        }
        for p in &self.pending {
            for s in &p.slots {
                if let Err(e) = s.playback.mute_all() {
                    failure.get_or_insert(e);
                }
            }
        }
        if let Some(e) = failure {
            return Err(e);
        }
        if let Some(s) = selected {
            s.playback.as_ref().unwrap().configure_audio(
                false,
                s.settings.volume,
                Some(&s.monitor),
            )?;
        }
        self.audio_route.set(route);
        self.audio_dirty.set(false);
        Ok(())
    }
}
