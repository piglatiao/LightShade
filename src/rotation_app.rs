use crate::{config, library::Target};

pub fn settings(settings: &config::Settings, target: &Target) -> config::SlideshowSettings {
    let mut value = settings.slideshow.clone();
    if let Target::Monitor(id) = target {
        if let Some(rotation) = settings
            .monitor_assignments
            .iter()
            .find(|entry| entry.id == *id)
            .and_then(|entry| entry.rotation.as_ref())
        {
            value.paths = rotation.paths.clone();
            value.folder = rotation.folder.clone();
            value.interval_seconds = rotation.interval_seconds.unwrap_or(value.interval_seconds);
            value.random_order = rotation.random_order;
            value.running = rotation.running;
            value.last_path = rotation.last_path.clone();
            value.current_index = value
                .last_path
                .as_ref()
                .and_then(|path| {
                    value
                        .paths
                        .iter()
                        .position(|item| item.eq_ignore_ascii_case(path))
                })
                .unwrap_or(0);
        }
    }
    value
}

pub fn inherits_interval(settings: &config::Settings, target: &Target) -> bool {
    match target {
        Target::All => false,
        Target::Monitor(id) => settings
            .monitor_assignments
            .iter()
            .find(|entry| entry.id == *id)
            .and_then(|entry| entry.rotation.as_ref())
            .is_none_or(|rotation| rotation.interval_seconds.is_none()),
    }
}

pub fn store(
    settings: &mut config::Settings,
    target: &Target,
    value: config::SlideshowSettings,
    inherit_interval: bool,
) {
    let Target::Monitor(id) = target else {
        settings.slideshow = value;
        return;
    };
    let index = match settings
        .monitor_assignments
        .iter()
        .position(|entry| entry.id == *id)
    {
        Some(index) => index,
        None => {
            settings
                .monitor_assignments
                .push(config::MonitorAssignment {
                    id: id.clone(),
                    media_path: settings.main_image.clone(),
                    mode: settings.image.mode.clone(),
                    crop: None,
                    crop_lock_to_monitor: true,
                    source_id: None,
                    video: None,
                    rotation: None,
                });
            settings.monitor_assignments.len() - 1
        }
    };
    settings.monitor_assignments[index].rotation = Some(config::MonitorRotation {
        paths: value.paths,
        folder: value.folder,
        interval_seconds: (!inherit_interval).then_some(value.interval_seconds),
        random_order: value.random_order,
        running: value.running,
        last_path: value.last_path,
    });
}

pub fn edit(
    settings: &mut config::Settings,
    target: &Target,
    operation: impl FnOnce(&mut config::SlideshowSettings),
) {
    let inherit = inherits_interval(settings, target);
    let mut value = self::settings(settings, target);
    operation(&mut value);
    store(settings, target, value, inherit);
}

/// A successful manual replacement only pauses rotations which can overwrite that target.
pub fn pause_manual(settings: &mut config::Settings, monitor: Option<&str>) {
    if monitor.is_none() || settings.slideshow.scope == config::SlideshowScope::AllScreens {
        settings.slideshow.running = false;
    }
    if let Some(id) = monitor {
        edit(settings, &Target::Monitor(id.into()), |value| {
            value.running = false
        });
    } else {
        for entry in &mut settings.monitor_assignments {
            if let Some(rotation) = &mut entry.rotation {
                rotation.running = false;
            }
        }
    }
}

pub fn current(settings: &mut config::Settings, target: &Target, path: &str, index: usize) {
    edit(settings, target, |value| {
        value.last_path = Some(path.into());
        value.current_index = index;
    });
}
