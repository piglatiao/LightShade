pub use crate::config::CropRect;

impl CropRect {
    pub const FULL: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    pub fn clamped(self) -> Option<Self> {
        if ![self.x, self.y, self.width, self.height]
            .iter()
            .all(|v| v.is_finite())
            || self.width <= 0.0
            || self.height <= 0.0
        {
            return None;
        }
        let x = self.x.clamp(0.0, 1.0);
        let y = self.y.clamp(0.0, 1.0);
        let right = (self.x + self.width).clamp(0.0, 1.0);
        let bottom = (self.y + self.height).clamp(0.0, 1.0);
        (right > x && bottom > y).then_some(Self {
            x,
            y,
            width: right - x,
            height: bottom - y,
        })
    }

    pub fn contains(self, p: (f32, f32)) -> bool {
        p.0 >= self.x && p.0 <= self.x + self.width && p.1 >= self.y && p.1 <= self.y + self.height
    }

    pub fn moved(self, dx: f32, dy: f32) -> Self {
        Self {
            x: (self.x + dx).clamp(0.0, 1.0 - self.width),
            y: (self.y + dy).clamp(0.0, 1.0 - self.height),
            ..self
        }
    }

    // Aspect is in normalized source coordinates, NOT preview/window coordinates.
    pub fn fit_aspect(self, aspect: f32) -> Self {
        let (width, height) = if self.width > self.height * aspect {
            (self.height * aspect, self.height)
        } else {
            (self.width, self.width / aspect)
        };
        Self {
            x: self.x + (self.width - width) * 0.5,
            y: self.y + (self.height - height) * 0.5,
            width,
            height,
        }
    }
}

pub fn normalized_aspect(source: (u32, u32), target: (u32, u32)) -> f32 {
    (f64::from(target.0.max(1)) * f64::from(source.1.max(1))
        / (f64::from(target.1.max(1)) * f64::from(source.0.max(1)))) as f32
}

pub fn from_points(start: (f32, f32), end: (f32, f32), aspect: Option<f32>) -> Option<CropRect> {
    let start = (start.0.clamp(0.0, 1.0), start.1.clamp(0.0, 1.0));
    let end = (end.0.clamp(0.0, 1.0), end.1.clamp(0.0, 1.0));
    let dx = end.0 - start.0;
    let dy = end.1 - start.1;
    let mut width = dx.abs();
    let mut height = dy.abs();
    if let Some(aspect) = aspect {
        if width > height * aspect {
            height = width / aspect;
        } else {
            width = height * aspect;
        }
    }
    if width <= f32::EPSILON || height <= f32::EPSILON {
        return None;
    }
    // Scale both axes together when hitting an edge so the aspect cannot drift.
    let available_x = if dx < 0.0 { start.0 } else { 1.0 - start.0 };
    let available_y = if dy < 0.0 { start.1 } else { 1.0 - start.1 };
    let scale = 1.0_f32.min(available_x / width).min(available_y / height);
    width *= scale;
    height *= scale;
    if width <= f32::EPSILON || height <= f32::EPSILON {
        return None;
    }
    Some(CropRect {
        x: if dx < 0.0 {
            (start.0 - width).max(0.0)
        } else {
            start.0
        },
        y: if dy < 0.0 {
            (start.1 - height).max(0.0)
        } else {
            start.1
        },
        width,
        height,
    })
}
