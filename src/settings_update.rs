use crate::config::Settings;

pub fn apply(settings: &mut Settings, flags: usize) {
    settings.video.pause_on_fullscreen = flags & (1 << 11) != 0;
    settings.video.pause_on_lock = flags & (1 << 12) != 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ImageDisplayMode, VideoTarget};

    #[test]
    fn general_options_change_pause_rules_and_keep_media_preferences() {
        let mut settings = Settings::default();
        settings.image.mode = ImageDisplayMode::Fit;
        settings.per_monitor_images = true;
        settings.video.target = VideoTarget::Monitor("portrait".into());
        settings.video.mute = false;
        settings.video.loop_playback = false;
        let image = settings.image.clone();
        let video = settings.video.clone();

        apply(&mut settings, 1 << 12);

        assert_eq!(settings.image, image);
        assert!(settings.per_monitor_images);
        assert_eq!(
            settings.video,
            crate::config::VideoSettings {
                pause_on_fullscreen: false,
                ..video
            }
        );
    }
}
