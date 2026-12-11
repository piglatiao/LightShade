use crate::config::Settings;

pub fn apply(settings: &mut Settings, flags: usize) {
    settings.video.pause_on_fullscreen = flags & (1 << 11) != 0;
    settings.video.pause_on_lock = flags & (1 << 12) != 0;
}
