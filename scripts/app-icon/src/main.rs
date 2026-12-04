//! Offscreen AppKit app icon, using the exact production resting crown.
//! No application, status item, timer, service or network is created.

#[allow(dead_code)]
#[path = "../../../ios/native/crates/erlkonig-crown/src/lib.rs"]
mod crown;

use objc2::{AnyThread, rc::Retained};
use objc2_app_kit::{
    NSBezierPath, NSBitmapImageFileType, NSBitmapImageRep, NSCalibratedRGBColorSpace, NSColor,
    NSGraphicsContext,
};
use objc2_foundation::{NSDictionary, NSPoint, NSRect, NSSize};
use std::{path::Path, time::Duration};

// Shared with the iOS crown in ios/app/render-icon.py and the Lissajous RAL 9010 palette.
const CROWN_RGB: [u8; 3] = [247, 249, 239];

// Short registration crosses frame the crown; both asset formats use these segments.
fn register_segments(size: f64) -> Vec<[(f64, f64); 2]> {
    let mut segments = Vec::new();
    for x in [0.23 * size, 0.77 * size] {
        for y in [0.29 * size, 0.71 * size] {
            let arm = 0.024 * size;
            segments.push([(x - arm, y), (x + arm, y)]);
            segments.push([(x, y - arm), (x, y + arm)]);
        }
    }
    segments
}
const REGISTER_WIDTH: f64 = 0.0065;
const REGISTER_OPACITY: f64 = 0.48;

fn scaled_points(points: &[crown::Point], size: f64) -> Vec<NSPoint> {
    let min_x = points.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
    let max_x = points.iter().map(|p| p.x).fold(f64::NEG_INFINITY, f64::max);
    let min_y = points.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
    let max_y = points.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max);
    let scale = size * 0.64 / (max_x - min_x);
    let centre_x = (min_x + max_x) * 0.5;
    let centre_y = (min_y + max_y) * 0.5;
    points.iter().map(|p| NSPoint::new(
        size * 0.5 + (p.x - centre_x) * scale,
        size * 0.5 + (p.y - centre_y) * scale,
    )).collect()
}

fn render(size: usize, points: &[crown::Point]) -> Retained<NSBitmapImageRep> {
    // AppKit owns explicit RGBA8 storage, freshly cleared to transparent.
    let bitmap = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(), std::ptr::null_mut(), size as isize,
            size as isize, 8, 4, true, false, NSCalibratedRGBColorSpace,
            (size * 4) as isize, 32,
        )
    }.expect("RGBA bitmap");
    unsafe {
        std::slice::from_raw_parts_mut(bitmap.bitmapData(), size * size * 4).fill(0);
    }
    let context =
        NSGraphicsContext::graphicsContextWithBitmapImageRep(&bitmap).expect("offscreen context");
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&context));
    let size = size as f64;
    let inset = size / 16.0;
    let tile = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
        NSRect::new(
            NSPoint::new(inset, inset),
            NSSize::new(size - 2.0 * inset, size - 2.0 * inset),
        ),
        size * 0.185,
        size * 0.185,
    );
    NSColor::colorWithSRGBRed_green_blue_alpha(32.0 / 255.0, 35.0 / 255.0, 38.0 / 255.0, 1.0)
        .setFill();
    tile.fill();

    let crown_points = scaled_points(points, size);
    let position = |point: &NSPoint| NSPoint::new(point.x, size - point.y);
    let crown = NSBezierPath::bezierPath();
    crown.moveToPoint(position(&crown_points[0]));
    for point in &crown_points[1..] {
        crown.lineToPoint(position(point));
    }
    crown.closePath();
    let [r, g, b] = CROWN_RGB.map(|c| f64::from(c) / 255.0);
    NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, 1.0).setFill();
    crown.fill();
    let marks = NSBezierPath::bezierPath();
    for [(x1, y1), (x2, y2)] in register_segments(size) {
        marks.moveToPoint(NSPoint::new(x1, size - y1));
        marks.lineToPoint(NSPoint::new(x2, size - y2));
    }
    NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, REGISTER_OPACITY).setStroke();
    marks.setLineWidth(size * REGISTER_WIDTH);
    marks.stroke();
    NSGraphicsContext::restoreGraphicsState_class();
    bitmap
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let destination = std::env::args()
        .nth(1)
        .ok_or("usage: erlkonig-app-icon OUTPUT_ICONSET")?;
    let destination = Path::new(&destination);
    std::fs::create_dir_all(destination)?;
    let idle = crown::frame(Duration::ZERO, None, false, false);
    assert!(!idle.animating);
    assert_eq!(idle, crown::frame(Duration::MAX, None, false, false));
    if let Some(svg_path) = std::env::args_os().nth(2) {
        let coords = scaled_points(&idle.points, 1024.0).into_iter()
            .map(|p| format!("{:.3},{:.3}", p.x, p.y))
            .collect::<Vec<_>>().join(" ");
        let [r, g, b] = CROWN_RGB;
        let fill = format!("#{r:02x}{g:02x}{b:02x}");
        let marks = register_segments(1024.0).into_iter()
            .map(|[(x1, y1), (x2, y2)]| format!("M{x1:.3} {y1:.3}L{x2:.3} {y2:.3}"))
            .collect::<Vec<_>>().join(" ");
        let line = 1024.0 * REGISTER_WIDTH;
        std::fs::write(svg_path, format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024"><polygon fill="{fill}" points="{coords}"/><path d="{marks}" fill="none" stroke="{fill}" opacity="{REGISTER_OPACITY}" stroke-width="{line}"/></svg>"#
        ))?;
    }
    // Render each required backing size directly from the vector; never scale
    // a raster or substitute a small-size shape for the production geometry.
    for (points, scale) in [
        (16, 1),
        (16, 2),
        (32, 1),
        (32, 2),
        (128, 1),
        (128, 2),
        (256, 1),
        (256, 2),
        (512, 1),
        (512, 2),
    ] {
        let size = points * scale;
        let bitmap = render(size, &idle.points);
        assert_eq!(
            (bitmap.pixelsWide(), bitmap.pixelsHigh()),
            (size as isize, size as isize)
        );
        assert_eq!(bitmap.bytesPerRow(), (size * 4) as isize);
        let pixels = unsafe { std::slice::from_raw_parts(bitmap.bitmapData(), size * size * 4) };
        assert!(pixels.chunks_exact(4).any(|p| p[3] == 255 && p[0] > 230 && p[1] > p[0] && p[0] > p[2]));
        assert!(pixels.chunks_exact(4).any(|p| p[3] > 0 && p[3] < 255));
        assert!(
            (0..size)
                .all(|x| pixels[x * 4 + 3] == 0 && pixels[((size - 1) * size + x) * 4 + 3] == 0)
        );
        assert!(
            (0..size).all(
                |y| pixels[y * size * 4 + 3] == 0 && pixels[(y * size + size - 1) * 4 + 3] == 0
            )
        );
        let png = unsafe {
            bitmap.representationUsingType_properties(
                NSBitmapImageFileType::PNG,
                &NSDictionary::new(),
            )
        }
        .expect("PNG representation");
        let retina = if scale == 2 { "@2x" } else { "" };
        let name = format!("icon_{points}x{points}{retina}.png");
        std::fs::write(destination.join(&name), png.to_vec())?;
        println!(
            "{name}: {size}x{size}, exact production idle vector, off-white on charcoal, transparent border"
        );
    }
    Ok(())
}
