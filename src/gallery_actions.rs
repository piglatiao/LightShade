use crate::config::Settings;
use crate::*;

impl App {
    pub(super) fn gallery_relink(&mut self, old: PathBuf) {
        let owner = self
            .gallery_window
            .as_ref()
            .map_or(self.owner, |window| window.hwnd());
        let paths = match choose_files(owner, false) {
            Ok(paths) => paths,
            Err(error) => {
                self.gallery_feedback(&format!("无法打开文件选择器。{error}"));
                return;
            }
        };
        let Some(new) = paths.first() else {
            return;
        };
        if paths.len() != 1 {
            self.gallery_feedback("重新关联时请选择一个文件。");
            return;
        }
        let mut candidate = self.settings.clone();
        let result = match media_status::relink(&mut candidate, &old, new) {
            Ok(result) => result,
            Err(error) => {
                self.gallery_feedback(&error.to_string());
                return;
            }
        };
        if !self.persist_media_edit(&candidate) {
            return;
        }
        self.settings = candidate;
        self.refresh_media_edit();
        self.gallery_feedback(&format!(
            "已更新 {} 处路径引用。{}",
            result.total(),
            if result.requires_reapply() {
                "当前壁纸记录已更新，请重新应用。"
            } else {
                ""
            }
        ));
    }

    pub(super) fn gallery_clear_invalid(&mut self) {
        let owner = self
            .gallery_window
            .as_ref()
            .map_or(self.owner, |window| window.hwnd());
        let confirmed = unsafe {
            MessageBoxW(
                Some(owner),
                w!(
                    "清理最近记录和图片轮播列表中的缺失或不支持的素材记录？\n\n原始文件和当前显示器壁纸记录会保留。"
                ),
                APP_NAME,
                MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2,
            ) == IDYES
        };
        if !confirmed {
            return;
        }
        let mut candidate = self.settings.clone();
        let result = media_status::clear_invalid_records(&mut candidate);
        if !self.persist_media_edit(&candidate) {
            return;
        }
        self.settings = candidate;
        self.refresh_media_edit();
        self.gallery_feedback(&format!(
            "已清理 {} 条失效记录（最近库 {} 条，图片轮播 {} 条）。",
            result.total(),
            result.recent_media,
            result.slideshow_paths + result.rotation_paths
        ));
    }

    fn persist_media_edit(&mut self, candidate: &Settings) -> bool {
        let Some(locations) = &self.locations else {
            self.gallery_feedback("用户数据目录不可用，无法保存修改。");
            return false;
        };
        if let Err(error) = config::save(locations, candidate) {
            self.gallery_feedback(&format!("无法保存修改。{error}"));
            return false;
        }
        true
    }

    fn refresh_media_edit(&mut self) {
        if let Some(window) = &mut self.gallery_window {
            window.invalidate_sources();
            window.refresh(&self.settings);
        }
        self.refresh_rotation_sources();
    }
}
