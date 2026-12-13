//! 图片预处理 —— 发给视觉模型之前，把手机原图压到「看得清又不慢」的尺寸。
//!
//! 手机拍/截的图动辄 4~8MB，base64 之后 7MB 起步。两个后果：
//!   1. 上传到本机网关再转上游，光请求体就要传好几秒；
//!   2. 视觉模型按分辨率切 token，一张 12MP 照片能有上万 token，生成要 60s+，
//!      而手机端 `/api/chat` 只有 60s 超时 —— 用户看到的就是「发了图，她没回」。
//!
//! 这里统一压到长边 ≤ 1280 的 JPEG（q=85）：体积一般降到 200~400KB，
//! 视觉识别的信息量基本无损。解码失败、压完反而更大、没超阈值 —— 一律原样返回，
//! 绝不因为压缩把这条消息弄丢。

use base64::Engine;

/// 长边上限（像素）。1280 足够看清截图里的字，token 又不会爆。
const MAX_EDGE: u32 = 1280;
const JPEG_QUALITY: u8 = 85;
/// base64 长度低于这个值（≈600KB 原始字节）就不折腾了。
const MIN_B64_LEN: usize = 800_000;
/// 即使是小尺寸、但原始体积仍然很大的图（PNG 截图），也重编码一次。
const HEAVY_BYTES: usize = 1_500_000;

pub struct Prepared {
    pub base64: String,
    pub mime: String,
    /// 供日志用：`4032x3024 5.2MB -> 1280x960 214KB`
    pub note: String,
}

/// 过大就压缩；不需要压或压不动返回 `None`（调用方继续用原图）。
pub fn downscale_if_large(b64: &str, mime: Option<&str>) -> Option<Prepared> {
    let trimmed = b64.trim();
    // 兼容 `data:image/jpeg;base64,xxxx` 前缀
    let payload = match trimmed.split_once(',') {
        Some((head, rest)) if head.starts_with("data:") => rest,
        _ => trimmed,
    };
    if payload.len() < MIN_B64_LEN {
        return None;
    }

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    let img = image::load_from_memory(&bytes).ok()?;

    let (w, h) = (img.width(), img.height());
    let longest = w.max(h);
    if longest <= MAX_EDGE && bytes.len() < HEAVY_BYTES {
        return None;
    }

    let scale = (MAX_EDGE as f32 / longest as f32).min(1.0);
    let (nw, nh) = (
        ((w as f32 * scale).round() as u32).max(1),
        ((h as f32 * scale).round() as u32).max(1),
    );
    let resized = if scale < 1.0 {
        img.resize_exact(nw, nh, image::imageops::FilterType::Triangle)
    } else {
        img
    };

    let rgb = resized.to_rgb8();
    let mut out: Vec<u8> = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
    encoder
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .ok()?;

    // 压完反而更大（原图本来就很小的 JPEG）→ 不值得，保住原图质量。
    if out.len() >= bytes.len() {
        return None;
    }

    let _ = mime; // 原 mime 只用于排查，输出一律 JPEG
    Some(Prepared {
        base64: base64::engine::general_purpose::STANDARD.encode(&out),
        mime: "image/jpeg".to_string(),
        note: format!(
            "{}x{} {:.1}MB -> {}x{} {:.0}KB",
            w,
            h,
            bytes.len() as f64 / 1_048_576.0,
            rgb.width(),
            rgb.height(),
            out.len() as f64 / 1024.0
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noisy_png(w: u32, h: u32) -> Vec<u8> {
        // 噪点图：PNG 压不动，体积接近真实手机照片
        let mut img = image::RgbImage::new(w, h);
        let mut seed: u32 = 12345;
        for (x, y, px) in img.enumerate_pixels_mut() {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *px = image::Rgb([
                (seed >> 16) as u8,
                (seed >> 8) as u8,
                (x ^ y) as u8,
            ]);
        }
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn shrinks_large_photo() {
        let png = noisy_png(3024, 4032);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let prep = downscale_if_large(&b64, Some("image/png")).expect("大图应该被压缩");
        assert_eq!(prep.mime, "image/jpeg");
        assert!(prep.base64.len() < b64.len() / 2, "压完应该明显变小");
        let out = base64::engine::general_purpose::STANDARD
            .decode(&prep.base64)
            .unwrap();
        let img = image::load_from_memory(&out).unwrap();
        assert!(img.width().max(img.height()) <= MAX_EDGE);
    }

    #[test]
    fn keeps_small_image_untouched() {
        let png = noisy_png(320, 240);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        assert!(downscale_if_large(&b64, Some("image/png")).is_none());
    }

    #[test]
    fn accepts_data_url_prefix() {
        let png = noisy_png(3024, 4032);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let data_url = format!("data:image/png;base64,{}", b64);
        assert!(downscale_if_large(&data_url, Some("image/png")).is_some());
    }
}
