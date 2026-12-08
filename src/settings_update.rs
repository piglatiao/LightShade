use crate::config::{ImageDisplayMode, Settings};

#[derive(Debug, PartialEq, Eq)]
pub struct Effects {
    pub image_changed: bool,
    pub video_changed: bool,
}
pub fn candidate(current: &Settings, flags: usize) -> (Settings, Effects) {
    let mut next = current.clone();
    next.image.mode = match flags & 0xff {
        1 => ImageDisplayMode::Fill,
        2 => ImageDisplayMode::Fit,
        3 => ImageDisplayMode::Stretch,
        4 => ImageDisplayMode::Crop,
        _ => ImageDisplayMode::System,
    };
    next.video.loop_playback = flags & (1 << 8) != 0;
    next.video.mute = flags & (1 << 9) != 0;
    next.video.pause_on_fullscreen = flags & (1 << 11) != 0;
    next.video.pause_on_lock = flags & (1 << 12) != 0;
    let effects = Effects {
        image_changed: next.image != current.image,
        video_changed: next.video != current.video,
    };
    (next, effects)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CropRect, MonitorAssignment};
    #[test]
    fn startup_or_video_only_change_preserves_monitor_images_and_crop() {
        let mut current = Settings {
            per_monitor_images: true,
            ..Default::default()
        };
        current.monitor_assignments.push(MonitorAssignment {
            id: "portrait".into(),
            media_path: Some("source.png".into()),
            mode: ImageDisplayMode::Crop,
            crop: Some(CropRect {
                x: 0.2,
                y: 0.1,
                width: 0.4,
                height: 0.8,
            }),
            crop_lock_to_monitor: true,
            source_id: Some("identity".into()),
        });
        let defaults = (1 << 8) | (1 << 9) | (1 << 11) | (1 << 12);
        let (next, effects) = candidate(&current, defaults | (1 << 14));
        assert_eq!(
            effects,
            Effects {
                image_changed: false,
                video_changed: false
            }
        );
        assert_eq!(next.monitor_assignments, current.monitor_assignments);
        assert!(next.per_monitor_images);
        let (_, effects) = candidate(&current, defaults & !(1 << 9));
        assert_eq!(
            effects,
            Effects {
                image_changed: false,
                video_changed: true
            }
        );
        let (_, effects) = candidate(&current, defaults | 2);
        assert_eq!(
            effects,
            Effects {
                image_changed: true,
                video_changed: false
            }
        );
    }
}
