#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Inactive,
    Loading,
    Playing,
    Manual,
    Locked,
    Fullscreen,
    Ended,
    Failed,
}
impl State {
    pub fn text(self) -> &'static str {
        match self {
            Self::Inactive => "当前为图片壁纸",
            Self::Loading => "正在验证视频…",
            Self::Playing => "视频播放中",
            Self::Manual => "视频已手动暂停",
            Self::Locked => "视频已暂停：锁屏",
            Self::Fullscreen => "视频已暂停：全屏应用",
            Self::Ended => "视频播放结束",
            Self::Failed => "视频播放失败，可重试或更换文件",
        }
    }
    pub fn should_pause(self) -> bool {
        self != Self::Playing
    }
}
pub fn state(
    manual: bool,
    locked: bool,
    fullscreen: bool,
    ended: bool,
    settings: &crate::config::VideoSettings,
) -> State {
    if manual {
        State::Manual
    } else if locked && settings.pause_on_lock {
        State::Locked
    } else if fullscreen && settings.pause_on_fullscreen {
        State::Fullscreen
    } else if ended {
        State::Ended
    } else {
        State::Playing
    }
}
