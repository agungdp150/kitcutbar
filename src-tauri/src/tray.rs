//! The cat's status dot.

use tauri::image::Image;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Dot {
    None,
    Working,
    Finished,
    Waiting,
}

impl Dot {
    fn color(self) -> Option<[u8; 3]> {
        match self {
            Dot::None => None,
            Dot::Working => Some([52, 199, 89]),
            Dot::Finished => Some([10, 132, 255]),
            Dot::Waiting => Some([255, 159, 10]),
        }
    }
}

/// The cat with a dot in the lower right corner, set apart by a transparent ring.
pub fn icon(dot: Dot) -> tauri::Result<Image<'static>> {
    let base = Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    let (w, h) = (base.width(), base.height());
    let mut px = base.rgba().to_vec();
    if let Some(color) = dot.color() {
        let r = w as f32 * 0.21;
        let ring = w as f32 * 0.06;
        let (cx, cy) = (w as f32 - r, h as f32 - r);
        for (i, p) in px.chunks_exact_mut(4).enumerate() {
            let (x, y) = ((i as u32 % w) as f32 + 0.5, (i as u32 / w) as f32 + 0.5);
            let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
            let keep = (d - r - ring + 0.5).clamp(0.0, 1.0);
            p[3] = (p[3] as f32 * keep) as u8;
            let cover = (r - d + 0.5).clamp(0.0, 1.0);
            if cover > 0.0 {
                p[..3].copy_from_slice(&color);
                p[3] = (cover * 255.0) as u8;
            }
        }
    }
    Ok(Image::new_owned(px, w, h))
}
