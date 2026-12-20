//! Desktop Duplication can bake the cursor into a frame or provide a
//! separate pointer plane. Only the latter needs compositing. Keep the
//! pointer snapshot with its corresponding asynchronous texture readback.
use std::sync::Arc;
use windows::Win32::Graphics::Dxgi::{
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, IDXGIOutputDuplication,
};

#[derive(Clone, Default)]
pub(super) struct Pointer {
    position: Option<(i32, i32)>,
    shape: Option<Arc<Shape>>,
}

struct Shape {
    width: usize,
    height: usize,
    pitch: usize,
    kind: u32,
    data: Vec<u8>,
}

impl Shape {
    fn new(info: DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: Vec<u8>) -> Option<Self> {
        let width = info.Width as usize;
        let height = info.Height as usize;
        let pitch = info.Pitch as usize;
        let kind = info.Type;
        let mono = kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        if !mono
            && kind != DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32
            && kind != DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32
        {
            return None;
        }
        let row = if mono { width.div_ceil(8) } else { width * 4 };
        if width == 0
            || height == 0
            || width > 1024
            || height > 2048
            || pitch < row
            || pitch.checked_mul(height)? > data.len()
            || (mono && !height.is_multiple_of(2))
        {
            return None;
        }
        // Monochrome pointers store the AND mask followed by the XOR mask.
        let height = if mono { height / 2 } else { height };
        Some(Self {
            width,
            height,
            pitch,
            kind,
            data,
        })
    }

    fn read(dupl: &IDXGIOutputDuplication, size: u32) -> Option<Self> {
        if size == 0 || size > 4 * 1024 * 1024 {
            return None;
        }
        let mut data = vec![0; size as usize];
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let mut written = 0;
        unsafe {
            dupl.GetFramePointerShape(size, data.as_mut_ptr().cast(), &mut written, &mut info)
                .ok()?;
        }
        data.truncate(written as usize);
        Self::new(info, data)
    }

    // RGBA and whether to XOR with the underlying desktop.
    fn pixel(&self, x: usize, y: usize) -> ([u8; 4], bool) {
        if self.kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
            let at = y * self.pitch + x / 8;
            let bit = 0x80 >> (x & 7);
            let and = self.data[at] & bit != 0;
            let xor = self.data[at + self.height * self.pitch] & bit != 0;
            let gray = if xor { 255 } else { 0 };
            return (
                [gray, gray, gray, if and && !xor { 0 } else { 255 }],
                and && xor,
            );
        }
        let at = y * self.pitch + 4 * x;
        let [b, g, r, a] = self.data[at..at + 4].try_into().unwrap();
        if self.kind == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
            ([r, g, b, 255], a != 0)
        } else {
            ([r, g, b, a], false)
        }
    }
}

impl Pointer {
    pub(super) fn update(
        &mut self,
        dupl: &IDXGIOutputDuplication,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> bool {
        let moved = self.update_position(info);
        if info.PointerShapeBufferSize > 0 {
            self.shape = Shape::read(dupl, info.PointerShapeBufferSize).map(Arc::new);
            return moved || self.position.is_some();
        }
        moved
    }

    fn update_position(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) -> bool {
        if info.LastMouseUpdateTime == 0 {
            return false; // No new pointer metadata. Retain the previous plane.
        }
        let pointer = info.PointerPosition;
        // DXGI already supplies the top-left corner in monitor coordinates.
        // Applying the hotspot or polling the live cursor here causes drift.
        let next = pointer
            .Visible
            .as_bool()
            .then_some((pointer.Position.x, pointer.Position.y));
        let changed = self.position != next;
        self.position = next;
        changed
    }

    pub(super) fn draw(&self, nv12: &mut [u8], dst: (u32, u32), src: (i32, i32)) {
        let (Some((x, y)), Some(shape)) = (self.position, &self.shape) else {
            return;
        };
        let (w, h) = (dst.0 as usize, dst.1 as usize);
        if src.0 <= 0
            || src.1 <= 0
            || w == 0
            || h == 0
            || !w.is_multiple_of(2)
            || !h.is_multiple_of(2)
            || nv12.len() < w * h * 3 / 2
        {
            return;
        }
        let (sw, sh) = (src.0 as usize, src.1 as usize);
        let left = (x as i64 * w as i64).div_euclid(sw as i64);
        let top = (y as i64 * h as i64).div_euclid(sh as i64);
        let (luma, chroma) = nv12.split_at_mut(w * h);
        for dy in 0..(shape.height * h).div_ceil(sh) {
            let oy = (top + dy as i64) as usize;
            if oy >= h {
                continue;
            }
            for dx in 0..(shape.width * w).div_ceil(sw) {
                let ox = (left + dx as i64) as usize;
                if ox >= w {
                    continue;
                }
                let ([r, g, b, a], xor) = shape.pixel(dx * sw / w, dy * sh / h);
                if a == 0 {
                    continue;
                }
                let i = oy * w + ox;
                let uv = (oy / 2) * w + (ox & !1);
                let (mut r, mut g, mut b) = (r as i32, g as i32, b as i32);
                if xor {
                    if r | g | b == 0 {
                        continue;
                    }
                    let c = luma[i] as i32 - 16;
                    let u = chroma[uv] as i32 - 128;
                    let v = chroma[uv + 1] as i32 - 128;
                    r ^= ((298 * c + 459 * v + 128) >> 8).clamp(0, 255);
                    g ^= ((298 * c - 55 * u - 136 * v + 128) >> 8).clamp(0, 255);
                    b ^= ((298 * c + 541 * u + 128) >> 8).clamp(0, 255);
                }
                let blend = |base: u8, value: i32| {
                    let alpha = a as i32;
                    ((base as i32 * (255 - alpha) + value * alpha + 127) / 255) as u8
                };
                // Studio-range BT.709, matching the desktop converter.
                luma[i] = blend(luma[i], ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16);
                chroma[uv] = blend(chroma[uv], ((-26 * r - 87 * g + 113 * b + 128) >> 8) + 128);
                chroma[uv + 1] = blend(
                    chroma[uv + 1],
                    ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::{Foundation::POINT, Graphics::Dxgi::DXGI_OUTDUPL_POINTER_POSITION};

    fn movement(visible: bool, x: i32) -> DXGI_OUTDUPL_FRAME_INFO {
        DXGI_OUTDUPL_FRAME_INFO {
            LastMouseUpdateTime: 123,
            PointerPosition: DXGI_OUTDUPL_POINTER_POSITION {
                Visible: visible.into(),
                Position: POINT { x, y: 1 },
            },
            ..Default::default()
        }
    }

    fn arrow() -> Pointer {
        let info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Width: 1,
            Height: 1,
            Pitch: 4,
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32,
            HotSpot: POINT { x: 2, y: 1 },
        };
        Pointer {
            position: None,
            shape: Some(Arc::new(Shape::new(info, vec![255; 4]).unwrap())),
        }
    }

    #[test]
    fn embedded_or_hidden_pointer_is_never_overlaid() {
        let mut pointer = arrow();
        pointer.update_position(&movement(true, 2));
        assert!(pointer.update_position(&movement(false, 5)));
        let mut desktop = [16; 48];
        desktop[11] = 235; // OS-composited cursor, already part of the image
        let mut frame = desktop;
        pointer.draw(&mut frame, (8, 4), (8, 4));
        assert_eq!(frame, desktop);
    }

    #[test]
    fn moving_pointer_stays_with_its_frame_without_trails() {
        let mut next = arrow();
        let desktop = [16; 48];
        for i in 0..300 {
            let x = (7 * i) % 8;
            next.update_position(&movement(true, x));
            let ready = next.clone();
            assert!(!next.update_position(&DXGI_OUTDUPL_FRAME_INFO::default()));
            assert_eq!(next.position, ready.position);
            next.update_position(&movement(true, (x + 3) % 8));
            // The newer position must not appear on an older frame.
            let mut sample = desktop;
            ready.draw(&mut sample, (8, 4), (8, 4));
            assert_eq!(sample[8 + x as usize], 235);
            assert_eq!(sample[..32].iter().filter(|&&y| y != 16).count(), 1);
        }
    }

    #[test]
    fn monochrome_masks_and_clipped_cursor_edges() {
        let info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Width: 4,
            Height: 2,
            Pitch: 1,
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
            ..Default::default()
        };
        assert!(Shape::new(info, vec![0]).is_none());
        let shape = Shape::new(info, vec![0b00110000, 0b01010000]).unwrap();
        assert_eq!(shape.pixel(0, 0), ([0, 0, 0, 255], false));
        assert_eq!(shape.pixel(1, 0), ([255; 4], false));
        assert_eq!(shape.pixel(2, 0), ([0; 4], false));
        assert_eq!(shape.pixel(3, 0), ([255; 4], true));
        let p = Pointer {
            position: Some((-1, 0)),
            shape: Some(Arc::new(shape)),
        };
        let mut frame = [128; 12];
        p.draw(&mut frame, (4, 2), (4, 2));
        assert_eq!(frame[0], 235);
        assert_eq!(frame[1], 128);
        assert_eq!(frame[3], 128);
    }

    #[test]
    fn masked_color_and_scale_do_not_draw_transparent_background() {
        let info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Width: 4,
            Height: 1,
            Pitch: 16,
            Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32,
            ..Default::default()
        };
        let mut pixels = vec![0; 16];
        pixels[11] = 255; // XOR with zero leaves the desktop as-is
        let p = Pointer {
            position: Some((2, 0)),
            shape: Some(Arc::new(Shape::new(info, pixels).unwrap())),
        };
        let mut frame = [128; 12];
        p.draw(&mut frame, (4, 2), (8, 4));
        assert_eq!(frame[..4], [128, 16, 128, 128]);
    }
}
