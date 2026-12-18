// Procedural app icon, shared by build.rs (to make the .ico) and the app
// (window + tray icon). No image files or image crates needed.

/// Returns an RGBA (straight alpha) image of `size` x `size` pixels.
/// `recording` turns the dot bright red; otherwise it is a softer red.
#[allow(dead_code)]
pub fn icon_rgba(size: u32, recording: bool) -> Vec<u8> {
    let s = size as f32;
    let mut out = vec![0u8; (size * size * 4) as usize];
    let radius = s * 0.22; // corner radius of the tile
    let dot_r = s * 0.25;
    let ring_r = s * 0.36;
    let c = s / 2.0;
    let dot = if recording { [239u8, 68, 68] } else { [229u8, 72, 77] };
    for y in 0..size {
        for x in 0..size {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            // Rounded-square coverage (signed distance, 1px antialiasing).
            let qx = (px - c).abs() - (c - radius);
            let qy = (py - c).abs() - (c - radius);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - radius;
            let tile_a = (0.5 - outside).clamp(0.0, 1.0);
            if tile_a <= 0.0 {
                continue;
            }
            // Tile: dark slate with a slight vertical gradient.
            let t = py / s;
            let mut col = [
                30.0 + 12.0 * (1.0 - t),
                32.0 + 12.0 * (1.0 - t),
                40.0 + 16.0 * (1.0 - t),
            ];
            let d = ((px - c).powi(2) + (py - c).powi(2)).sqrt();
            // Thin light ring.
            let ring_w = (s * 0.045).max(1.0);
            let ring_a = (ring_w / 2.0 + 0.5 - (d - ring_r).abs()).clamp(0.0, 1.0) * 0.85;
            let ring = if recording { [239.0, 68.0, 68.0] } else { [235.0, 235.0, 235.0] };
            for i in 0..3 {
                col[i] = col[i] * (1.0 - ring_a) + ring[i] * ring_a;
            }
            // Record dot.
            let dot_a = (dot_r + 0.5 - d).clamp(0.0, 1.0);
            for i in 0..3 {
                col[i] = col[i] * (1.0 - dot_a) + dot[i] as f32 * dot_a;
            }
            let o = ((y * size + x) * 4) as usize;
            out[o] = col[0] as u8;
            out[o + 1] = col[1] as u8;
            out[o + 2] = col[2] as u8;
            out[o + 3] = (tile_a * 255.0) as u8;
        }
    }
    out
}
