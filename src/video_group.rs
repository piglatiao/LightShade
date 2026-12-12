use crate::{
    config::{VideoDisplayMode, VideoSettings, VideoTarget},
    desktop::DesktopWindow,
    monitors::Monitor,
    video::Video,
};
use std::{
    cell::{Cell, RefCell},
    path::Path,
};
use windows::{
    Win32::Foundation::{E_FAIL, HWND},
    core::{Error, Result},
};

pub struct Playback {
    players: Vec<Player>,
    display_mode: Cell<VideoDisplayMode>,
    audio_monitor: RefCell<Option<String>>,
    pub ready: bool,
    pub paused: bool,
    pub ended: bool,
}
struct Player {
    monitor_id: String,
    video: Video,
    window: DesktopWindow,
    ready: bool,
    ended: bool,
}
pub fn targets<'a>(
    monitors: &'a [Monitor],
    target: &VideoTarget,
    allow_fallback: bool,
) -> Result<(Vec<&'a Monitor>, bool)> {
    let selected: Vec<_> = match target {
        VideoTarget::All => monitors.iter().collect(),
        VideoTarget::Primary => crate::monitors::target(monitors, None)
            .into_iter()
            .collect(),
        VideoTarget::Monitor(id) => monitors.iter().filter(|m| m.id == *id).collect(),
    };
    if !selected.is_empty() {
        return Ok((selected, false));
    }
    if allow_fallback && let Some(primary) = crate::monitors::target(monitors, None) {
        return Ok((vec![primary], true));
    }
    Err(Error::new(
        E_FAIL,
        "视频目标显示器已断开，请重新选择显示器。",
    ))
}
pub fn player_muted(global_mute: bool, index: usize) -> bool {
    global_mute || index != 0
}
// Unknown/disconnected preferences fall back to the first player in monitor order.
pub fn audio_index<'a>(
    ids: impl IntoIterator<Item = &'a str>,
    preferred: Option<&str>,
) -> Option<usize> {
    let mut first = None;
    for (index, id) in ids.into_iter().enumerate() {
        first.get_or_insert(index);
        if preferred == Some(id) {
            return Some(index);
        }
    }
    first
}

impl Playback {
    pub fn new(
        owner: HWND,
        path: &Path,
        settings: &VideoSettings,
        monitors: &[Monitor],
        restoring: bool,
    ) -> Result<(Self, bool)> {
        let (targets, fallback) = targets(monitors, &settings.target, restoring)?;
        let mut players = Vec::new();
        for monitor in targets {
            let window = DesktopWindow::for_monitor(monitor.bounds).map_err(|e| {
                Error::new(
                    e.code(),
                    "Windows 桌面壁纸层不可用，请等待资源管理器恢复后重试。",
                )
            })?;
            let video = Video::new(window.hwnd(), path, owner, settings.loop_playback, true)?;
            video.set_volume(settings.volume)?;
            players.push(Player {
                monitor_id: monitor.id.clone(),
                video,
                window,
                ready: false,
                ended: false,
            });
        }
        let playback = Self {
            players,
            display_mode: Cell::new(settings.display_mode),
            audio_monitor: RefCell::new(settings.audio_monitor.clone()),
            ready: false,
            paused: true,
            ended: false,
        };
        playback.configure_settings(settings)?;
        Ok((playback, fallback))
    }
    pub fn contains(&self, id: usize) -> bool {
        self.players.iter().any(|p| p.video.id() == id)
    }
    pub fn id(&self) -> usize {
        self.players[0].video.id()
    }
    pub fn alive(&self) -> bool {
        self.players.iter().all(|p| p.window.is_alive())
    }
    pub fn mark_ready(&mut self, id: usize) -> Result<bool> {
        if let Some(player) = self.players.iter_mut().find(|p| p.video.id() == id) {
            player.video.update_layout_with(
                player.window.hwnd(),
                self.display_mode.get(),
                player.window.background(),
            )?;
            player.ready = true;
        }
        self.ready = self.players.iter().all(|p| p.ready);
        Ok(self.ready)
    }
    pub fn mark_ended(&mut self, id: usize) {
        if let Some(player) = self.players.iter_mut().find(|p| p.video.id() == id) {
            player.ended = true;
        }
        self.ended = self.players.iter().all(|p| p.ended);
    }
    pub fn show(&self) -> Result<()> {
        for p in &self.players {
            p.window.show()?;
        }
        Ok(())
    }
    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        for p in &self.players {
            p.video.set_paused(paused)?;
        }
        self.paused = paused;
        Ok(())
    }
    // Legacy callers retain the chosen audio monitor and the current volume/layout.
    pub fn configure(&self, looping: bool, mute: bool) -> Result<()> {
        self.mute_all()?;
        for p in &self.players {
            p.video.configure(looping, true)?;
        }
        self.apply_audio(mute, self.audio_monitor.borrow().as_deref())
    }

    pub fn configure_settings(&self, settings: &VideoSettings) -> Result<()> {
        self.mute_all()?;
        for p in &self.players {
            p.video.configure(settings.loop_playback, true)?;
            p.video.set_volume(settings.volume)?;
        }
        self.display_mode.set(settings.display_mode);
        *self.audio_monitor.borrow_mut() = settings.audio_monitor.clone();
        self.refresh_layout()?;
        self.apply_audio(settings.mute, settings.audio_monitor.as_deref())
    }

    // Registry integration can first silence every group, then enable one chosen group.
    pub fn mute_all(&self) -> Result<()> {
        let mut first_error = None;
        for p in &self.players {
            if let Err(error) = p.video.set_muted(true) {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub fn configure_audio(&self, mute: bool, volume: u8, monitor: Option<&str>) -> Result<()> {
        self.mute_all()?;
        for p in &self.players {
            p.video.set_volume(volume)?;
        }
        *self.audio_monitor.borrow_mut() = monitor.map(str::to_owned);
        self.apply_audio(mute, monitor)
    }

    pub fn has_monitor(&self, monitor: &str) -> bool {
        self.players.iter().any(|p| p.monitor_id == monitor)
    }

    fn apply_audio(&self, mute: bool, monitor: Option<&str>) -> Result<()> {
        let selected = audio_index(self.players.iter().map(|p| p.monitor_id.as_str()), monitor);
        for (index, p) in self.players.iter().enumerate() {
            if !mute && selected == Some(index) {
                return p.video.set_muted(false);
            }
        }
        Ok(())
    }

    pub fn refresh_layout(&self) -> Result<()> {
        let background = crate::desktop::background_color();
        for p in &self.players {
            p.window.set_background(background);
            p.window.resize()?;
            if p.ready {
                p.video
                    .update_layout_with(p.window.hwnd(), self.display_mode.get(), background)?;
            }
        }
        Ok(())
    }
    pub fn restart(&mut self) -> Result<()> {
        for p in &mut self.players {
            p.video.restart()?;
            p.ended = false;
        }
        self.ended = false;
        Ok(())
    }
}
