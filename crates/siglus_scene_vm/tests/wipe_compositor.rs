#![cfg(not(target_arch = "wasm32"))]

use siglus_scene_vm::{
    assets::RgbaImage,
    image_manager::ImageManager,
    layer::{RenderFrame, RenderSprite, Sprite, WipeRenderPlan},
    render::Renderer,
};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;

fn gradient(images: &mut ImageManager, pixel: impl Fn(u32, u32) -> [u8; 4]) -> RenderSprite {
    let mut rgba = Vec::new();
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            rgba.extend(pixel(x, y));
        }
    }
    let image = images.insert_image(RgbaImage {
        width: WIDTH,
        height: HEIGHT,
        center_x: 0,
        center_y: 0,
        rgba,
    });
    RenderSprite::new(
        None,
        None,
        Sprite {
            image_id: Some(image),
            visible: true,
            ..Default::default()
        },
    )
}

#[test]
#[ignore = "requires a GPU adapter"]
fn wipe_progress_preserves_stage_order_focus_and_mask_contrast() {
    let mut images = ImageManager::new(std::env::temp_dir());
    let old = gradient(&mut images, |x, _| [(4 * x) as u8, 0, 0, 255]);
    let new = gradient(&mut images, |_, y| [0, (8 * y) as u8, 255, 255]);
    let mut renderer = pollster::block_on(Renderer::new_offscreen(WIDTH, HEIGHT, 1.0)).unwrap();
    let mut capture = |kind, options: &[i32], progress| {
        let frame = RenderFrame {
            sprites: vec![],
            wipe: Some(WipeRenderPlan {
                under: vec![],
                current: vec![new.clone()],
                next: vec![old.clone()],
                over: vec![],
                wipe_type: kind,
                option: options.to_vec(),
                progress,
                mask_image_id: None,
                random_seed: 47,
            }),
        };
        // The warmed offscreen ring reads the preceding submission.
        renderer.render_frame(&images, &frame).unwrap();
        renderer.render_frame(&images, &frame).unwrap();
        let mut rgba = vec![0; (WIDTH * HEIGHT * 4) as usize];
        renderer.read_offscreen_rgba(&mut rgba).unwrap();
        rgba
    };
    let probe_pixel = |pixels: Vec<u8>, expected: [u8; 3]| {
        let offset = ((23 * WIDTH + 47) * 4) as usize;
        let rgb = &pixels[offset..offset + 3];
        assert!(
            rgb.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 1),
            "{rgb:?} vs {expected:?}"
        );
    };

    // At (47.5, 23.5), the five-tap blur samples a weighted mean of
    // 2.44 steps toward (16, 8). The ten-tap variant samples 2.85 steps.
    let cross = [16, 8, 0, 0, 5, 0, 4];
    probe_pixel(capture(240, &cross, 0.0), [188, 0, 0]);
    probe_pixel(capture(240, &cross, 0.5), [84, 83, 128]);
    probe_pixel(capture(240, &cross, 1.0), [0, 184, 255]);
    probe_pixel(capture(241, &[16, 8, 0, 0, 2, 0, 4, 0], 0.2), [132, 37, 51]);
    probe_pixel(
        capture(241, &[16, 8, 0, 0, 2, 0, 4, 1], 0.2),
        [38, 130, 204],
    );

    let frame = capture(41, &[6, 1, 1], 0.5);
    let blue: Vec<_> = frame
        .chunks_exact(WIDTH as usize * 4)
        .map(|row| {
            assert!(row.chunks_exact(4).all(|px| px[2] == row[2]));
            row[2]
        })
        .collect();
    assert!(blue.contains(&0) && blue.contains(&255));
    assert!(blue.iter().any(|&value| value > 0 && value < 255));
}
