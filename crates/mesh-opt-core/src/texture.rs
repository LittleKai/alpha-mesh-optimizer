use crate::types::{
    CancelToken, EncodedTexture, OptError, TexturePayload, MAX_TEXTURE_DIMENSION,
    MAX_TEXTURE_RGBA_BYTES,
};
use fast_image_resize::images::Image as FirImage;
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::jpeg::JpegEncoder;
use image::{ColorType, ImageEncoder, ImageFormat, ImageReader};
use std::collections::HashMap;
use std::io::Cursor;

fn validate_dimensions(w: u32, h: u32) -> Result<(), OptError> {
    if w == 0 || h == 0 || w > MAX_TEXTURE_DIMENSION || h > MAX_TEXTURE_DIMENSION {
        return Err(OptError::TextureSafety(format!(
            "Texture dimensions {w}x{h} exceed cap ({MAX_TEXTURE_DIMENSION}x{MAX_TEXTURE_DIMENSION})."
        )));
    }
    let rgba = (w as u64) * (h as u64) * 4;
    if rgba > MAX_TEXTURE_RGBA_BYTES {
        return Err(OptError::TextureSafety(format!(
            "Texture RGBA size ({rgba} bytes) exceeds 256 MiB cap."
        )));
    }
    Ok(())
}

pub fn process_textures<F>(
    textures: &[TexturePayload],
    max_tex_size: u32,
    webp_quality: f32,
    strip_textures: bool,
    cancel: &CancelToken,
    on_progress: F,
) -> Result<Vec<Option<EncodedTexture>>, OptError>
where
    F: FnMut(usize, usize),
{
    process_textures_with_format(
        textures,
        max_tex_size,
        webp_quality,
        strip_textures,
        true,
        cancel,
        on_progress,
    )
}

/// Processes textures either as `EXT_texture_webp` (`use_webp = true`) or standard glTF 2.0 core
/// `image/jpeg` (opaque) / `image/png` (alpha) (`use_webp = false`) for universal DCC compatibility.
pub fn process_textures_with_format<F>(
    textures: &[TexturePayload],
    max_tex_size: u32,
    webp_quality: f32,
    strip_textures: bool,
    use_webp: bool,
    cancel: &CancelToken,
    mut on_progress: F,
) -> Result<Vec<Option<EncodedTexture>>, OptError>
where
    F: FnMut(usize, usize),
{
    if strip_textures || textures.is_empty() {
        return Ok(vec![None; textures.len()]);
    }

    let total = textures.len();
    let mut cache: HashMap<(u64, bool), EncodedTexture> = HashMap::new();
    let mut out = Vec::with_capacity(total);
    let mut resizer = Resizer::new();
    let quality_pct = (webp_quality.clamp(0.1, 1.0) * 100.0).round();

    for (idx, tex) in textures.iter().enumerate() {
        cancel.check()?;
        let cache_key = (tex.content_hash, tex.is_linear_data);
        if let Some(cached) = cache.get(&cache_key) {
            out.push(Some(cached.clone()));
            on_progress(idx + 1, total);
            continue;
        }

        let reader = ImageReader::new(Cursor::new(&tex.raw_bytes))
            .with_guessed_format()
            .map_err(|e| OptError::TextureSafety(format!("Texture '{}' format error: {e}", tex.name)))?;
        let detected_fmt = reader.format();
        let (orig_w, orig_h) = reader
            .into_dimensions()
            .map_err(|e| OptError::TextureSafety(format!("Texture '{}' header error: {e}", tex.name)))?;
        validate_dimensions(orig_w, orig_h)?;

        let needs_resize = max_tex_size > 0 && orig_w.max(orig_h) > max_tex_size;
        let orig_valid_for_target = detected_fmt.and_then(|fmt| match fmt {
            ImageFormat::Png => Some(("image/png", false)),
            ImageFormat::Jpeg => Some(("image/jpeg", false)),
            ImageFormat::WebP if use_webp => Some(("image/webp", true)),
            _ => None,
        });

        // Keep original bytes untouched when Keep mode is active and format matches target profile
        // (avoiding 6x PNG bloat on already-JPEG linear data maps like ORM while never degrading
        // lossless data maps to lossy formats).
        if max_tex_size == 0 {
            if let Some((mime_str, is_webp)) = orig_valid_for_target {
                let encoded = EncodedTexture {
                    bytes: tex.raw_bytes.clone(),
                    mime_type: mime_str.to_string(),
                    is_webp,
                    width: orig_w,
                    height: orig_h,
                };
                cache.insert(cache_key, encoded.clone());
                out.push(Some(encoded));
                on_progress(idx + 1, total);
                continue;
            }
        }

        let dyn_img = ImageReader::new(Cursor::new(&tex.raw_bytes))
            .with_guessed_format()
            .map_err(|e| OptError::TextureSafety(format!("Texture '{}' read error: {e}", tex.name)))?
            .decode()
            .map_err(|e| OptError::TextureSafety(format!("Texture '{}' decode error: {e}", tex.name)))?;

        let rgba = dyn_img.to_rgba8();
        let (src_w, src_h) = rgba.dimensions();
        validate_dimensions(src_w, src_h)?;

        let (dst_w, dst_h, final_rgba): (u32, u32, Vec<u8>) =
            if max_tex_size > 0 && src_w.max(src_h) > max_tex_size {
                let scale = (max_tex_size as f64) / (src_w.max(src_h) as f64);
                let tw = ((src_w as f64) * scale).round().max(1.0) as u32;
                let th = ((src_h as f64) * scale).round().max(1.0) as u32;
                let src_img = FirImage::from_vec_u8(src_w, src_h, rgba.into_raw(), PixelType::U8x4)
                    .map_err(|e| OptError::TextureSafety(format!("Resize source error: {e}")))?;
                let mut dst_img = FirImage::new(tw, th, PixelType::U8x4);
                let resize_opts = ResizeOptions::new()
                    .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
                resizer
                    .resize(&src_img, &mut dst_img, Some(&resize_opts))
                    .map_err(|e| OptError::TextureSafety(format!("Lanczos3 resize error: {e}")))?;
                (tw, th, dst_img.into_vec())
            } else {
                (src_w, src_h, rgba.into_raw())
            };

        let encoded = if use_webp {
            let encoder = webp::Encoder::from_rgba(&final_rgba, dst_w, dst_h);
            // Data maps (normal, metallicRoughness, occlusion) MUST use lossless WebP (VP8L)
            // so YUV 4:2:0 chroma subsampling never corrupts tangent normals or packed ORM channels.
            let webp_mem = if tex.is_linear_data {
                encoder.encode_lossless()
            } else {
                encoder.encode(quality_pct)
            };
            EncodedTexture {
                bytes: webp_mem.to_vec(),
                mime_type: "image/webp".to_string(),
                is_webp: true,
                width: dst_w,
                height: dst_h,
            }
        } else {
            let has_alpha = final_rgba.as_chunks::<4>().0.iter().any(|px| px[3] < 255);
            if tex.is_linear_data || has_alpha {
                let mut png_bytes = Vec::new();
                let img = image::RgbaImage::from_raw(dst_w, dst_h, final_rgba).ok_or_else(|| {
                    OptError::TextureSafety("Failed to construct RGBA buffer for PNG encode.".to_string())
                })?;
                img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
                    .map_err(|e| OptError::TextureSafety(format!("PNG encode error: {e}")))?;
                EncodedTexture {
                    bytes: png_bytes,
                    mime_type: "image/png".to_string(),
                    is_webp: false,
                    width: dst_w,
                    height: dst_h,
                }
            } else {
                let mut rgb = Vec::with_capacity((dst_w as usize) * (dst_h as usize) * 3);
                for px in final_rgba.as_chunks::<4>().0 {
                    rgb.extend_from_slice(&px[0..3]);
                }
                let mut jpg_bytes = Vec::new();
                let jpeg_q = (quality_pct as u8).clamp(40, 95);
                JpegEncoder::new_with_quality(&mut jpg_bytes, jpeg_q)
                    .write_image(&rgb, dst_w, dst_h, ColorType::Rgb8.into())
                    .map_err(|e| OptError::TextureSafety(format!("JPEG encode error: {e}")))?;
                EncodedTexture {
                    bytes: jpg_bytes,
                    mime_type: "image/jpeg".to_string(),
                    is_webp: false,
                    width: dst_w,
                    height: dst_h,
                }
            }
        };
        let encoded = match orig_valid_for_target {
            Some((mime_str, is_webp)) if !needs_resize && encoded.bytes.len() >= tex.raw_bytes.len() => {
                EncodedTexture {
                    bytes: tex.raw_bytes.clone(),
                    mime_type: mime_str.to_string(),
                    is_webp,
                    width: orig_w,
                    height: orig_h,
                }
            }
            _ => encoded,
        };
        cache.insert(cache_key, encoded.clone());
        out.push(Some(encoded));
        on_progress(idx + 1, total);
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::fnv1a_64;
    use image::{ImageBuffer, Rgba};

    #[test]
    fn resizes_and_deduplicates_textures_to_webp() {
        let mut img = ImageBuffer::<Rgba<u8>, Vec<u8>>::new(64, 32);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgba([(x * 3) as u8, (y * 7) as u8, 180, 255]);
        }
        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();
        let hash = fnv1a_64(&png_bytes);
        let payloads = vec![
            TexturePayload {
                name: "TexA".to_string(),
                mime_type: "image/png".to_string(),
                raw_bytes: png_bytes.clone(),
                width: 64,
                height: 32,
                content_hash: hash,
                is_linear_data: false,
            },
            TexturePayload {
                name: "TexB_dup".to_string(),
                mime_type: "image/png".to_string(),
                raw_bytes: png_bytes,
                width: 64,
                height: 32,
                content_hash: hash,
                is_linear_data: false,
            },
        ];

        let encoded = process_textures(&payloads, 32, 0.8, false, &CancelToken::new(), |_, _| {})
            .unwrap();
        assert_eq!(encoded.len(), 2);
        let t0 = encoded[0].as_ref().unwrap();
        assert!(t0.is_webp);
        assert_eq!(t0.width, 32);
        assert_eq!(t0.height, 16);
        assert_eq!(&t0.bytes[0..4], b"RIFF");
        assert_eq!(&t0.bytes[8..12], b"WEBP");
        assert_eq!(t0.bytes, encoded[1].as_ref().unwrap().bytes);
    }

    #[test]
    fn phase4_preserves_linear_jpeg_and_never_bloats_or_downgrades_png_data() {
        let mut img = ImageBuffer::<Rgba<u8>, Vec<u8>>::new(64, 64);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgba([((x * 17) ^ (y * 13)) as u8, (x * 7 + y * 5) as u8, 128, 255]);
        }
        let rgb = image::DynamicImage::ImageRgba8(img.clone()).to_rgb8();
        let mut jpg_bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut jpg_bytes, 80)
            .write_image(&rgb, 64, 64, ColorType::Rgb8.into())
            .unwrap();
        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();

        let payloads = vec![
            TexturePayload {
                name: "ORM_Jpg".to_string(),
                mime_type: "image/jpeg".to_string(),
                raw_bytes: jpg_bytes.clone(),
                width: 64,
                height: 64,
                content_hash: fnv1a_64(&jpg_bytes),
                is_linear_data: true,
            },
            TexturePayload {
                name: "Normal_Png".to_string(),
                mime_type: "image/png".to_string(),
                raw_bytes: png_bytes.clone(),
                width: 64,
                height: 64,
                content_hash: fnv1a_64(&png_bytes),
                is_linear_data: true,
            },
        ];

        // Universal mode (use_webp = false): ORM JPEG stays JPEG (no 6x PNG bloat), Normal PNG stays PNG
        let out_u = process_textures_with_format(
            &payloads,
            2048,
            0.8,
            false,
            false,
            &CancelToken::new(),
            |_, _| {},
        )
        .unwrap();
        assert_eq!(out_u[0].as_ref().unwrap().mime_type, "image/jpeg");
        assert_eq!(out_u[0].as_ref().unwrap().bytes, jpg_bytes);
        assert_eq!(out_u[1].as_ref().unwrap().mime_type, "image/png");
        assert!(out_u[1].as_ref().unwrap().bytes.len() <= png_bytes.len());

        // Keep mode (max_tex_size = 0): linear JPEG stays exact original bytes
        let out_k = process_textures_with_format(
            &payloads,
            0,
            0.8,
            false,
            false,
            &CancelToken::new(),
            |_, _| {},
        )
        .unwrap();
        assert_eq!(out_k[0].as_ref().unwrap().bytes, jpg_bytes);
        assert_eq!(out_k[1].as_ref().unwrap().bytes, png_bytes);

        // WebP mode (use_webp = true): linear PNG is never converted to lossy WebP; keeps smaller of lossless WebP vs PNG
        let out_w = process_textures_with_format(
            &payloads,
            2048,
            0.8,
            false,
            true,
            &CancelToken::new(),
            |_, _| {},
        )
        .unwrap();
        assert!(out_w[0].as_ref().unwrap().bytes.len() <= jpg_bytes.len());
        assert!(out_w[1].as_ref().unwrap().bytes.len() <= png_bytes.len());
    }
}
