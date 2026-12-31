/// 视频播放器失败后的处理状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureDisposition {
    /// 本次失败需要向用户反馈。
    Report,
    /// 旧壁纸仍在，播放器会自动重试。
    Retrying,
    /// 重试结束或没有可用旧壁纸。
    Failed,
}
