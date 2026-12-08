use crate::{
    config::{VideoSettings, VideoTarget},
    desktop::DesktopWindow,
    monitors::Monitor,
    video::Video,
};
use std::path::Path;
use windows::{
    Win32::Foundation::{E_FAIL, HWND},
    core::{Error, Result},
};

pub struct Playback {
    players: Vec<Player>,
    pub ready: bool,
    pub paused: bool,
    pub ended: bool,
}
struct Player {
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
        for (index, monitor) in targets.into_iter().enumerate() {
            let window = DesktopWindow::for_monitor(monitor.bounds).map_err(|e| {
                Error::new(
                    e.code(),
                    "Windows 桌面壁纸层不可用，请等待资源管理器恢复后重试。",
                )
            })?;
            let video = Video::new(
                window.hwnd(),
                path,
                owner,
                settings.loop_playback,
                player_muted(settings.mute, index),
            )?;
            players.push(Player {
                video,
                window,
                ready: false,
                ended: false,
            });
        }
        Ok((
            Self {
                players,
                ready: false,
                paused: true,
                ended: false,
            },
            fallback,
        ))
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
            player.video.update_layout(player.window.hwnd())?;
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
    pub fn configure(&self, looping: bool, mute: bool) -> Result<()> {
        for (i, p) in self.players.iter().enumerate() {
            p.video.configure(looping, player_muted(mute, i))?;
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
#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::RECT;
    #[test]
    fn video_targets_follow_ids_and_fallback_without_duplicating_sound() {
        let a = Monitor {
            id: "a".into(),
            name: "A".into(),
            bounds: RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            primary: true,
            dpi: 96,
        };
        let b = Monitor {
            id: "b".into(),
            primary: false,
            ..a.clone()
        };
        let list = vec![a, b];
        assert_eq!(targets(&list, &VideoTarget::All, false).unwrap().0.len(), 2);
        assert_eq!(
            targets(&list, &VideoTarget::Monitor("b".into()), false)
                .unwrap()
                .0[0]
                .id,
            "b"
        );
        assert!(targets(&list, &VideoTarget::Monitor("gone".into()), false).is_err());
        let (fallback, flag) = targets(&list, &VideoTarget::Monitor("gone".into()), true).unwrap();
        assert!(flag);
        assert_eq!(fallback[0].id, "a");
        assert!(!player_muted(false, 0));
        assert!(player_muted(false, 1));
        assert!(player_muted(true, 0));
    }
}
