//! Cải thiện tương phản cho icon khay hệ thống đơn sắc tối trên nền tối.

use std::sync::Arc;

use crate::color::Color;
use crate::data::{Bitmap, Pic};
use crate::look::luminance;

/// Ngưỡng độ sáng tương đối WCAG phân biệt nền tối và nền sáng.
/// Mọi chủ đề tối hiện tại của Pilune đều có độ sáng <= 0,183 (để chữ trắng đạt >= 4,5:1).
const DARK_SURFACE_MAX_LUMA: f32 = 0.25;

/// Pixel có alpha nhỏ hơn ngưỡng này coi như rìa mờ, không đưa vào thống kê nhận diện.
const MIN_SAMPLE_ALPHA: u8 = 24;
/// Ngưỡng alpha đủ đặc để đo dải sắc độ bên trong icon (tránh rìa khử răng cưa làm nhiễu).
const OPAQUE_SAMPLE_ALPHA: u8 = 128;

/// Trả `true` khi màu nền đích là nền tối và icon đơn sắc đen sẽ bị chìm vào nền.
pub fn is_dark_surface(bg: Color) -> bool {
    luminance(bg) < DARK_SURFACE_MAX_LUMA
}

/// Tự động nâng độ dễ nhìn cho icon khay đơn sắc tối khi vẽ lên nền tối `bg`.
/// Trả nguyên `Pic` gốc (cùng `Arc`) nếu nền sáng, icon có màu, hoặc icon đã sáng sẵn.
pub fn adapt_for_surface(pic: &Pic, bg: Color) -> Pic {
    if !is_dark_surface(bg) {
        return pic.clone();
    }
    adapt_for_dark_surface(pic)
}

/// Kiểm tra và chuyển đổi icon đơn sắc tối sang tông sáng giữ tương phản nội bộ và kênh alpha.
pub fn adapt_for_dark_surface(pic: &Pic) -> Pic {
    let bmp = &pic.0;
    let Some(expected) = (bmp.w as usize).checked_mul(bmp.h as usize).and_then(|n| n.checked_mul(4)) else {
        return pic.clone();
    };
    if bmp.w == 0 || bmp.h == 0 || bmp.px.len() < expected {
        return pic.clone();
    }

    let pixels = &bmp.px[..expected];
    let mut a_sum: u64 = 0;
    let mut opaque_sum: u64 = 0;
    let mut luma_sum: f64 = 0.0;
    let mut chroma_sum: f64 = 0.0;
    let mut chroma_weight: u64 = 0;
    let mut bright_weight: u64 = 0;
    let mut hist_all = [0u64; 256];
    let mut hist_opaque = [0u64; 256];

    for p in pixels.as_chunks::<4>().0 {
        let a = p[3];
        if a < MIN_SAMPLE_ALPHA {
            continue;
        }
        let (r, g, b) = unpremul_rgb(p[2], p[1], p[0], a);
        let luma = srgb_luma(r, g, b);
        let chroma = r.max(g).max(b) - r.min(g).min(b);
        let w = u64::from(a);
        let bucket = (luma * 255.0).round().clamp(0.0, 255.0) as usize;

        a_sum += w;
        luma_sum += f64::from(luma) * w as f64;
        chroma_sum += f64::from(chroma) * w as f64;
        hist_all[bucket] += w;
        if a >= OPAQUE_SAMPLE_ALPHA {
            opaque_sum += w;
            hist_opaque[bucket] += w;
        }
        if chroma >= 0.16 {
            chroma_weight += w;
        }
        if luma >= 0.60 {
            bright_weight += w;
        }
    }

    if a_sum == 0 {
        return pic.clone();
    }

    let total = a_sum as f64;
    let chroma_share = chroma_weight as f64 / total;
    let mean_chroma = chroma_sum / total;
    let mean_luma = luma_sum / total;
    let bright_share = bright_weight as f64 / total;
    let p90_luma = percentile(&hist_all, a_sum, 0.90);

    // Giữ nguyên icon có màu, icon đã sáng sẵn, hoặc icon nền tối có nét/chữ trắng nổi rõ sẵn.
    let is_monochrome = chroma_share < 0.08 && mean_chroma < 0.06;
    let is_dark = mean_luma <= 0.35 && p90_luma <= 0.55 && bright_share < 0.08;
    if !is_monochrome || !is_dark {
        return pic.clone();
    }

    let (tone_hist, tone_sum) = if opaque_sum > 0 { (&hist_opaque, opaque_sum) } else { (&hist_all, a_sum) };
    let floor = percentile(tone_hist, tone_sum, 0.05).min(0.28);
    let p98 = percentile(tone_hist, tone_sum, 0.98);
    let spread = (p98 - floor).max(0.0);
    // Khi icon có nhiều sắc độ tối bên trong (như vòng tròn đen + chữ M xám), nới nhẹ tương phản
    // sau khi đảo sáng để chi tiết bên trong không bị bệt thành một khối trắng phẳng.
    let boost = ((spread - 0.06) / 0.06).clamp(0.0, 1.0);

    let mut out = Vec::with_capacity(expected);
    for p in pixels.as_chunks::<4>().0 {
        let a = p[3];
        if a == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        let (r, g, b) = unpremul_rgb(p[2], p[1], p[0], a);
        let chroma = r.max(g).max(b) - r.min(g).min(b);
        // Nếu icon đơn sắc tối có kèm một chấm trạng thái nhỏ có màu (ví dụ chấm xanh đồng bộ) thì giữ nguyên chấm đó.
        if chroma >= 0.18 {
            out.extend_from_slice(p);
            continue;
        }
        let l = srgb_luma(r, g, b);
        let u = ((l - floor) / (1.0 - floor).max(1e-4)).clamp(0.0, 1.0);
        let base = (1.0 - u) * (1.0 - u);
        let new_l = if boost > 0.0 {
            let t = ((l - floor) / spread).clamp(0.0, 1.0);
            let target_low = (1.0 - spread * 2.0).clamp(0.18, 0.44);
            let stretched = 0.98 - t * (0.98 - target_low);
            (base * (1.0 - boost) + base.min(stretched) * boost).clamp(0.0, 1.0)
        } else {
            base
        };
        let nr = (new_l + (r - l)).clamp(0.0, 1.0);
        let ng = (new_l + (g - l)).clamp(0.0, 1.0);
        let nb = (new_l + (b - l)).clamp(0.0, 1.0);
        let af = f32::from(a);
        let premul = |v: f32| (v * af).round().clamp(0.0, af) as u8;
        out.extend_from_slice(&[premul(nb), premul(ng), premul(nr), a]);
    }

    Pic(Arc::new(Bitmap { w: bmp.w, h: bmp.h, px: out }))
}

fn unpremul_rgb(r: u8, g: u8, b: u8, a: u8) -> (f32, f32, f32) {
    if a == 255 {
        return (f32::from(r) / 255.0, f32::from(g) / 255.0, f32::from(b) / 255.0);
    }
    let af = f32::from(a);
    (
        (f32::from(r) / af).clamp(0.0, 1.0),
        (f32::from(g) / af).clamp(0.0, 1.0),
        (f32::from(b) / af).clamp(0.0, 1.0),
    )
}

fn srgb_luma(r: f32, g: f32, b: f32) -> f32 {
    (0.2126 * r + 0.7152 * g + 0.0722 * b).clamp(0.0, 1.0)
}

fn percentile(hist: &[u64; 256], total: u64, q: f64) -> f32 {
    let target = (total as f64 * q).ceil().max(1.0) as u64;
    let mut acc = 0u64;
    for (i, &count) in hist.iter().enumerate() {
        acc += count;
        if acc >= target {
            return i as f32 / 255.0;
        }
    }
    1.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{BLACK, WHITE};
    use crate::look::contrast_ratio;

    fn premul_bgra(r: u8, g: u8, b: u8, a: u8) -> [u8; 4] {
        let a16 = u16::from(a);
        [
            ((u16::from(b) * a16 + 127) / 255) as u8,
            ((u16::from(g) * a16 + 127) / 255) as u8,
            ((u16::from(r) * a16 + 127) / 255) as u8,
            a,
        ]
    }

    fn make_pic(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> Pic {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                px.extend_from_slice(&f(x, y));
            }
        }
        Pic(Arc::new(Bitmap { w, h, px }))
    }

    fn pixel_at(pic: &Pic, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * pic.0.w + x) * 4) as usize;
        [pic.0.px[i], pic.0.px[i + 1], pic.0.px[i + 2], pic.0.px[i + 3]]
    }

    fn unpremul_color(px: [u8; 4]) -> Color {
        let (r, g, b) = unpremul_rgb(px[2], px[1], px[0], px[3].max(1));
        Color {
            r: (r * 255.0).round() as u8,
            g: (g * 255.0).round() as u8,
            b: (b * 255.0).round() as u8,
            a: 1.0,
        }
    }

    #[test]
    fn dark_stroke_on_transparent_becomes_bright_and_preserves_alpha() {
        // Icon nét đen (như Dropbox / Claude / OpenAI / lưới 3×3) có rìa khử răng cưa.
        let src = make_pic(20, 20, |x, y| {
            if (8..12).contains(&x) && (3..17).contains(&y) {
                premul_bgra(12, 12, 12, 255)
            } else if (x == 7 || x == 12) && (3..17).contains(&y) {
                premul_bgra(12, 12, 12, 128)
            } else {
                [0, 0, 0, 0]
            }
        });
        let dark_bg = Color::rgb(0x16161a);
        let out = adapt_for_surface(&src, dark_bg);
        assert_ne!(out, src, "icon nét đen trên nền tối phải được chuyển sang tông sáng");

        // Nền trong suốt giữ nguyên hoàn toàn.
        assert_eq!(pixel_at(&out, 0, 0), [0, 0, 0, 0]);
        // Thân nét sáng rõ, tương phản cao trên nền tối.
        let core = pixel_at(&out, 9, 10);
        assert_eq!(core[3], 255);
        assert!(contrast_ratio(unpremul_color(core), dark_bg) >= 12.0, "core={core:?}");
        // Rìa khử răng cưa giữ nguyên alpha = 128 và được nhân sẵn alpha đúng chuẩn.
        let aa = pixel_at(&out, 7, 10);
        assert_eq!(aa[3], 128);
        assert!(aa[0] >= 120 && aa[1] >= 120 && aa[2] >= 120, "rìa AA phải sáng theo alpha: {aa:?}");
        assert!(aa[0] <= aa[3] && aa[1] <= aa[3] && aa[2] <= aa[3], "phải giữ đúng nhân sẵn alpha");
    }

    #[test]
    fn solid_dark_circle_with_dark_inner_letter_keeps_internal_contrast() {
        // Giả lập icon MEGA: vòng tròn đen đặc với chữ M xám tối bên trong.
        for inner_gray in [36u8, 56, 80, 104] {
            let src = make_pic(20, 20, |x, y| {
                let dx = x as f32 - 9.5;
                let dy = y as f32 - 9.5;
                if dx * dx + dy * dy > 8.5 * 8.5 {
                    return [0, 0, 0, 0];
                }
                let in_m = ((6..=7).contains(&x) || (12..=13).contains(&x)) && (6..=13).contains(&y)
                    || (8..=11).contains(&x) && (7..=9).contains(&y);
                if in_m {
                    premul_bgra(inner_gray, inner_gray, inner_gray, 255)
                } else {
                    premul_bgra(6, 6, 6, 255)
                }
            });

            let dark_bg = Color::rgb(0x141418);
            let out = adapt_for_surface(&src, dark_bg);
            assert_ne!(out, src, "icon kiểu MEGA (inner={inner_gray}) phải được nâng sáng");

            let circle_col = unpremul_color(pixel_at(&out, 10, 3));
            let letter_col = unpremul_color(pixel_at(&out, 6, 10));
            // Vòng tròn ngoài nổi bật trên nền tối.
            assert!(
                contrast_ratio(circle_col, dark_bg) >= 12.0,
                "vòng tròn phải sáng rõ trên nền tối (inner={inner_gray}): {circle_col:?}"
            );
            // Chữ M bên trong vẫn tách bạch rõ khỏi vòng tròn, không bị bệt trắng.
            assert!(
                contrast_ratio(circle_col, letter_col) >= 3.0,
                "chữ M phải giữ tương phản rõ với vòng tròn (inner={inner_gray}): circle={circle_col:?} letter={letter_col:?}"
            );
            assert_eq!(pixel_at(&out, 0, 0), [0, 0, 0, 0]);
        }
    }

    #[test]
    fn colorful_icon_is_not_modified() {
        // Icon nhiều màu (ví dụ iCloud / Office / Outlook / Orca).
        let src = make_pic(20, 20, |x, y| {
            if (2..18).contains(&x) && (2..18).contains(&y) {
                if x < 10 { premul_bgra(32, 130, 246, 255) } else { premul_bgra(234, 92, 42, 255) }
            } else {
                [0, 0, 0, 0]
            }
        });
        let out = adapt_for_surface(&src, Color::rgb(0x16161a));
        assert_eq!(out, src, "icon nhiều màu phải giữ nguyên bản gốc (cùng Arc)");

        // Icon nền tối nhưng có biểu tượng màu nổi (như thư mục tối + tia sét cam).
        let dark_with_accent = make_pic(20, 20, |x, y| {
            if (7..13).contains(&x) && (5..15).contains(&y) {
                premul_bgra(240, 128, 32, 255)
            } else if (2..18).contains(&x) && (2..18).contains(&y) {
                premul_bgra(28, 28, 32, 255)
            } else {
                [0, 0, 0, 0]
            }
        });
        let out2 = adapt_for_surface(&dark_with_accent, Color::rgb(0x16161a));
        assert_eq!(out2, dark_with_accent, "icon có điểm màu nổi không bị đảo sáng");
    }

    #[test]
    fn already_light_icon_is_not_inverted_to_dark() {
        // Icon nét trắng sẵn (như OneDrive / Notion / USB trắng).
        let white_stroke = make_pic(20, 20, |x, y| {
            if (6..14).contains(&x) && (6..14).contains(&y) {
                premul_bgra(240, 240, 240, 255)
            } else {
                [0, 0, 0, 0]
            }
        });
        let out = adapt_for_surface(&white_stroke, Color::rgb(0x16161a));
        assert_eq!(out, white_stroke, "icon sáng sẵn không được đổi thành tối");

        // Icon ô đen nhưng đã có nét trắng rõ bên trong (như FxSound).
        let dark_tile_white_glyph = make_pic(20, 20, |x, y| {
            if (7..13).contains(&x) && (4..16).contains(&y) {
                premul_bgra(250, 250, 250, 255)
            } else if (2..18).contains(&x) && (2..18).contains(&y) {
                premul_bgra(8, 8, 8, 255)
            } else {
                [0, 0, 0, 0]
            }
        });
        let out2 = adapt_for_surface(&dark_tile_white_glyph, Color::rgb(0x16161a));
        assert_eq!(out2, dark_tile_white_glyph, "icon nền đen có nét trắng sẵn không bị đảo");
    }

    #[test]
    fn dark_icon_is_not_inverted_on_light_surface() {
        let dark_stroke = make_pic(20, 20, |x, y| {
            if (6..14).contains(&x) && (6..14).contains(&y) {
                premul_bgra(10, 10, 10, 255)
            } else {
                [0, 0, 0, 0]
            }
        });
        assert!(!is_dark_surface(WHITE));
        assert!(!is_dark_surface(Color::rgb(0xeaeaea)));
        assert!(is_dark_surface(BLACK));
        assert!(is_dark_surface(Color::rgb(0x202020)));

        let out_white = adapt_for_surface(&dark_stroke, WHITE);
        let out_light = adapt_for_surface(&dark_stroke, Color::rgb(0xefefef));
        assert_eq!(out_white, dark_stroke, "trên nền trắng icon đen phải giữ nguyên");
        assert_eq!(out_light, dark_stroke, "trên nền sáng icon đen phải giữ nguyên");
    }

    #[test]
    fn dark_monochrome_with_tiny_color_dot_preserves_dot_color() {
        // Icon đen đơn sắc có kèm chấm xanh đồng bộ rất nhỏ (~3% diện tích).
        let src = make_pic(20, 20, |x, y| {
            if (15..18).contains(&x) && (15..18).contains(&y) {
                premul_bgra(34, 197, 94, 255)
            } else if (2..18).contains(&x) && (2..18).contains(&y) {
                premul_bgra(12, 12, 12, 255)
            } else {
                [0, 0, 0, 0]
            }
        });
        let out = adapt_for_surface(&src, Color::rgb(0x16161a));
        assert_ne!(out, src);
        // Phần thân tối sáng lên.
        let body = pixel_at(&out, 6, 6);
        assert!(body[2] >= 230 && body[1] >= 230 && body[0] >= 230, "body={body:?}");
        // Chấm xanh giữ nguyên màu xanh.
        assert_eq!(pixel_at(&out, 16, 16), premul_bgra(34, 197, 94, 255));
    }

    #[test]
    fn empty_or_transparent_bitmap_returns_unchanged() {
        let empty = Pic(Arc::new(Bitmap { w: 0, h: 0, px: vec![] }));
        assert_eq!(adapt_for_surface(&empty, BLACK), empty);

        let clear = make_pic(16, 16, |_, _| [0, 0, 0, 0]);
        assert_eq!(adapt_for_surface(&clear, BLACK), clear);
    }
}
