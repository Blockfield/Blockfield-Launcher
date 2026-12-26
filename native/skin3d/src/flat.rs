use crate::{Cape, Frame, Model, RenderSize, Result, Skin};
use image::{Pixel, Rgba, RgbaImage};

const FIGURE_WIDTH: u32 = 16;
const FIGURE_HEIGHT: u32 = 32;
const GAP: u32 = 2;
const PAIR_WIDTH: u32 = 2 * FIGURE_WIDTH + GAP;
const UNIT: f32 = 6.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Front,
    Back,
}

struct Limb {
    place: [u32; 2],
    size: [u32; 2],
    depth: u32,
    inner: [u32; 2],
    outer: [u32; 2],
}

fn limbs(model: Model) -> [Limb; 6] {
    let arm = if model == Model::Slim { 3 } else { 4 };
    let limb = |place, size, depth, inner, outer| Limb {
        place,
        size,
        depth,
        inner,
        outer,
    };
    [
        limb([4, 0], [8, 8], 8, [0, 0], [32, 0]),
        limb([4, 8], [8, 12], 4, [16, 16], [16, 32]),
        limb([4 - arm, 8], [arm, 12], 4, [40, 16], [40, 32]),
        limb([12, 8], [arm, 12], 4, [32, 48], [48, 48]),
        limb([4, 20], [4, 12], 4, [0, 16], [0, 32]),
        limb([8, 20], [4, 12], 4, [16, 48], [0, 48]),
    ]
}

struct Canvas {
    pixels: RgbaImage,
    origin: [u32; 2],
    unit: u32,
}

impl Canvas {
    fn paint(&mut self, texture: &RgbaImage, from: [u32; 2], to: [u32; 2], size: [u32; 2]) {
        let texel = texture.width() / 64;
        for y in 0..size[1] * self.unit {
            for x in 0..size[0] * self.unit {
                let source = texture.get_pixel(
                    from[0] * texel + x * texel / self.unit,
                    from[1] * texel + y * texel / self.unit,
                );
                self.pixels
                    .get_pixel_mut(
                        self.origin[0] + to[0] * self.unit + x,
                        self.origin[1] + to[1] * self.unit + y,
                    )
                    .blend(source);
            }
        }
    }

    fn figure(&mut self, skin: &Skin, side: Side, left: u32) {
        let limbs = limbs(skin.model());
        for outer in [false, true] {
            for limb in &limbs {
                let [u, v] = if outer { limb.outer } else { limb.inner };
                let [width, _] = limb.size;
                let (x, face) = match side {
                    Side::Front => (limb.place[0], limb.depth),
                    Side::Back => (FIGURE_WIDTH - limb.place[0] - width, 2 * limb.depth + width),
                };
                self.paint(
                    &skin.pixels,
                    [u + face, v + limb.depth],
                    [left + x, limb.place[1]],
                    limb.size,
                );
            }
        }
    }
}

/// Front and back of the skin, side by side, composed without a GPU.
/// The cape is drawn over the back. Pixels stay square at every scale factor.
pub fn flat_frame(size: RenderSize, skin: &Skin, cape: Option<&Cape>) -> Result<Frame> {
    let (width, height) = size.physical_size()?;
    let unit = ((UNIT * size.scale_factor) as u32)
        .min(width / PAIR_WIDTH)
        .min(height / FIGURE_HEIGHT)
        .max(1);
    let mut canvas = Canvas {
        pixels: RgbaImage::from_pixel(
            width.max(PAIR_WIDTH),
            height.max(FIGURE_HEIGHT),
            Rgba([0; 4]),
        ),
        origin: [
            width.saturating_sub(PAIR_WIDTH * unit) / 2,
            height.saturating_sub(FIGURE_HEIGHT * unit) / 2,
        ],
        unit,
    };
    let back = FIGURE_WIDTH + GAP;
    canvas.figure(skin, Side::Front, 0);
    canvas.figure(skin, Side::Back, back);
    if let Some(cape) = cape {
        canvas.paint(&cape.pixels, [1, 1], [back + 3, 8], [10, 16]);
    }
    let (width, height) = canvas.pixels.dimensions();
    Ok(Frame {
        width,
        height,
        rgba: canvas.pixels.into_raw(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: Rgba<u8> = Rgba([255, 0, 0, 255]);
    const GREEN: Rgba<u8> = Rgba([0, 255, 0, 255]);
    const BLUE: Rgba<u8> = Rgba([0, 0, 255, 255]);
    const CLEAR: Rgba<u8> = Rgba([0; 4]);

    fn fill(image: &mut RgbaImage, [x, y]: [u32; 2], [w, h]: [u32; 2], color: Rgba<u8>) {
        for py in y..y + h {
            for px in x..x + w {
                image.put_pixel(px, py, color);
            }
        }
    }

    fn png(image: &RgbaImage) -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut bytes, image::ImageFormat::Png)
            .expect("encode");
        bytes.into_inner()
    }

    fn skin(paint: impl Fn(&mut RgbaImage), model: Model) -> Skin {
        let mut image = RgbaImage::new(64, 64);
        paint(&mut image);
        Skin::from_png(&png(&image), model).expect("skin")
    }

    fn at(frame: &Frame, x: u32, y: u32) -> Rgba<u8> {
        let (left, top) = ((220 - PAIR_WIDTH * 6) / 2, (300 - FIGURE_HEIGHT * 6) / 2);
        let index = (((top + y * 6 + 3) * frame.width + left + x * 6 + 3) * 4) as usize;
        Rgba(frame.rgba[index..index + 4].try_into().expect("pixel"))
    }

    #[test]
    fn right_arm_is_left_in_front_and_right_from_behind() {
        let skin = skin(
            |image| {
                fill(image, [44, 20], [4, 12], RED);
                fill(image, [52, 20], [4, 12], GREEN);
            },
            Model::Classic,
        );
        let frame = flat_frame(RenderSize::default(), &skin, None).unwrap();
        assert_eq!(at(&frame, 0, 8), RED);
        assert_eq!(at(&frame, 12, 8), CLEAR);
        assert_eq!(at(&frame, 18, 8), CLEAR);
        assert_eq!(at(&frame, 30, 8), GREEN);
    }

    #[test]
    fn slim_arms_are_three_pixels_wide_and_touch_the_body() {
        let skin = skin(
            |image| {
                fill(image, [44, 20], [3, 12], RED);
                fill(image, [51, 20], [3, 12], GREEN);
            },
            Model::Slim,
        );
        let frame = flat_frame(RenderSize::default(), &skin, None).unwrap();
        assert_eq!(at(&frame, 0, 8), CLEAR);
        assert_eq!([1, 2, 3].map(|x| at(&frame, x, 8)), [RED; 3]);
        assert_eq!([30, 31, 32].map(|x| at(&frame, x, 8)), [GREEN; 3]);
        assert_eq!(at(&frame, 33, 8), CLEAR);
    }

    #[test]
    fn outer_layer_covers_the_head_and_cape_covers_only_the_back() {
        let skin = skin(
            |image| {
                fill(image, [8, 8], [8, 8], RED);
                fill(image, [40, 8], [8, 1], GREEN);
                fill(image, [20, 20], [8, 12], RED);
                fill(image, [32, 20], [8, 12], RED);
            },
            Model::Classic,
        );
        let mut cape = RgbaImage::new(64, 32);
        fill(&mut cape, [1, 1], [10, 16], BLUE);
        let cape = Cape::from_png(&png(&cape)).expect("cape");
        let frame = flat_frame(RenderSize::default(), &skin, Some(&cape)).unwrap();
        assert_eq!(at(&frame, 4, 0), GREEN);
        assert_eq!(at(&frame, 4, 1), RED);
        assert_eq!(at(&frame, 7, 10), RED);
        assert_eq!(at(&frame, 21, 8), BLUE);
        assert_eq!(at(&frame, 30, 23), BLUE);
        assert_eq!(at(&frame, 25, 24), CLEAR);
    }

    #[test]
    fn output_matches_the_physical_size_at_fractional_scales() {
        let skin = Skin::from_png(include_bytes!("../fixtures/skin.png"), Model::Classic).unwrap();
        for scale_factor in [0.1, 1.0, 1.25, 1.5, 2.0] {
            let size = RenderSize {
                scale_factor,
                ..RenderSize::default()
            };
            let frame = flat_frame(size, &skin, None).unwrap();
            assert_eq!(frame.rgba.len(), (frame.width * frame.height * 4) as usize);
            if scale_factor >= 1.0 {
                assert_eq!((frame.width, frame.height), size.physical_size().unwrap());
            }
        }
    }
}
