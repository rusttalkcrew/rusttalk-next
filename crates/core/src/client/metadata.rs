use std::io::Cursor;

use anyhow::{Context, Result, ensure};
use image::{AnimationDecoder, Frame, ImageDecoder, ImageFormat, Limits, codecs::gif::GifDecoder};
use reqwest::Method;
use serde_json::json;

use crate::keys::{IMAGE_PLAINTEXT, Metadata};

use super::{KeyClient, files::decode_limited};

const EDGE: u32 = 512;
/// Every banner picture (#813) is exactly this big: apps crop and scale to it first.
pub const BANNER_PICTURE_SIZE: [u32; 2] = [960, 240];
/// Animated banner pictures (#822) are GIFs at 4:1, at least this wide and at most as
/// wide as a still one: every frame has to fit the same size limit.
pub const BANNER_GIF_MIN_WIDTH: u32 = 240;
const MAX_FRAMES: usize = 100;
const MAX_DECODED: usize = 32 * 1024 * 1024;

impl KeyClient<'_> {
    /// Validate, encrypt and replace this member's avatar.
    pub async fn set_avatar(&self, bytes: &[u8]) -> Result<()> {
        decode_profile_image(bytes)?;
        let avatar_ct = self.encrypt_metadata(
            Metadata::Avatar,
            self.identity.certificate.person_id(),
            bytes,
        )?;
        self.request(Method::PUT, "/v1/me/profile")
            .json(&json!({ "avatar_ct": avatar_ct }))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Fill a never-set avatar atomically. Call only when the roster advertises
    /// `avatar_initialized`: older servers ignore conditional profile fields.
    pub async fn publish_default_avatar(&self, bytes: &[u8]) -> Result<bool> {
        decode_profile_image(bytes)?;
        let avatar_ct = self.encrypt_metadata(
            Metadata::Avatar,
            self.identity.certificate.person_id(),
            bytes,
        )?;
        let reply = self
            .request(Method::PUT, "/v1/me/profile")
            .json(&json!({ "avatar_ct": avatar_ct, "avatar_if_unset": true }))
            .send()
            .await?;
        if reply.status() == reqwest::StatusCode::PRECONDITION_FAILED {
            return Ok(false);
        }
        reply.error_for_status()?;
        Ok(true)
    }

    /// Validate, encrypt and replace this member's banner picture (#813).
    pub async fn set_banner_picture(&self, bytes: &[u8]) -> Result<()> {
        decode_banner_picture(bytes)?;
        let banner_picture_ct = self.encrypt_metadata(
            Metadata::BannerPicture,
            self.identity.certificate.person_id(),
            bytes,
        )?;
        self.request(Method::PUT, "/v1/me/banner-picture")
            .json(&json!({ "banner_picture_ct": banner_picture_ct }))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Delete this member's banner picture, so their generated banner shows again.
    pub async fn clear_banner_picture(&self) -> Result<()> {
        self.request(Method::DELETE, "/v1/me/banner-picture")
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Validate, encrypt and replace the server icon.
    pub async fn set_server_icon(&self, bytes: &[u8]) -> Result<()> {
        decode_profile_image(bytes)?;
        let icon_ct = self.encrypt_metadata(Metadata::ServerIcon, &self.space().id, bytes)?;
        self.request(Method::PUT, "/v1/space")
            .json(&json!({ "icon_ct": icon_ct }))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }
}

/// Decode a banner picture: a still PNG or JPEG of exactly [`BANNER_PICTURE_SIZE`], or
/// an animated GIF at exactly 4:1 from [`BANNER_GIF_MIN_WIDTH`] up to that width, with
/// the avatar's frame and memory limits. Anything else is refused, so a hostile one
/// can't make the app decode more.
pub fn decode_banner_picture(bytes: &[u8]) -> Result<Vec<Frame>> {
    decode_banner_frames(bytes, usize::MAX)
}

/// The first frame of `decode_banner_picture`, with the same checks on the file.
pub fn decode_banner_first_frame(bytes: &[u8]) -> Result<Frame> {
    Ok(decode_banner_frames(bytes, 1)?.remove(0))
}

fn decode_banner_frames(bytes: &[u8], take: usize) -> Result<Vec<Frame>> {
    ensure!(
        bytes.len() <= IMAGE_PLAINTEXT,
        "encoded image must fit in 256 KiB once encrypted"
    );
    let [width, height] = BANNER_PICTURE_SIZE;
    if image::guess_format(bytes).ok() != Some(ImageFormat::Gif) {
        let image = decode_limited(
            bytes,
            &[ImageFormat::Png, ImageFormat::Jpeg],
            width,
            u64::from(4 * width * height),
        )?;
        ensure!(
            (image.width(), image.height()) == (width, height),
            "banner picture has the wrong size"
        );
        return Ok(vec![Frame::new(image.into_rgba8())]);
    }
    let decoder = GifDecoder::new(Cursor::new(bytes))?;
    let (gif_width, gif_height) = decoder.dimensions();
    ensure!(
        gif_width == 4 * gif_height && (BANNER_GIF_MIN_WIDTH..=width).contains(&gif_width),
        "animated banner picture has the wrong size"
    );
    gif_frames(decoder, width, take)
}

/// Decode a PNG, JPEG or animated GIF into RGBA frames with their frame delays.
pub fn decode_profile_image(bytes: &[u8]) -> Result<Vec<Frame>> {
    decode_profile_frames(bytes, usize::MAX)
}

/// The first frame of `decode_profile_image`, with the same checks on the file. Apps
/// show only this until an animated picture plays.
pub fn decode_profile_first_frame(bytes: &[u8]) -> Result<Frame> {
    Ok(decode_profile_frames(bytes, 1)?.remove(0))
}

fn decode_profile_frames(bytes: &[u8], take: usize) -> Result<Vec<Frame>> {
    ensure!(
        bytes.len() <= IMAGE_PLAINTEXT,
        "encoded image must fit in 256 KiB once encrypted"
    );
    let format = image::guess_format(bytes).context("unknown image format")?;
    if format != ImageFormat::Gif {
        let image = decode_limited(
            bytes,
            &[ImageFormat::Png, ImageFormat::Jpeg],
            EDGE,
            MAX_DECODED as u64,
        )?;
        return Ok(vec![Frame::new(image.into_rgba8())]);
    }

    gif_frames(GifDecoder::new(Cursor::new(bytes))?, EDGE, take)
}

/// At most `take` frames of a GIF at most `edge` wide and high, within `MAX_FRAMES` and
/// `MAX_DECODED`.
fn gif_frames(
    mut decoder: GifDecoder<Cursor<&[u8]>>,
    edge: u32,
    take: usize,
) -> Result<Vec<Frame>> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(edge);
    limits.max_image_height = Some(edge);
    limits.max_alloc = Some(MAX_DECODED as u64);
    decoder.set_limits(limits)?;
    let (width, height) = decoder.dimensions();
    ensure!(width > 0 && height > 0, "GIF has an empty canvas");
    let limit = MAX_FRAMES.min(MAX_DECODED / (4 * width as usize * height as usize));
    let mut frames = Vec::new();
    for frame in decoder.into_frames().take(take) {
        ensure!(
            frames.len() < limit,
            "GIF frame or decoded memory limit exceeded"
        );
        frames.push(frame?);
    }
    ensure!(!frames.is_empty(), "GIF has no frames");
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Delay, DynamicImage, Rgba, RgbaImage, codecs::gif::GifEncoder};

    fn gif(width: u32, height: u32, frames: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut encoder = GifEncoder::new(&mut bytes);
        encoder.encode_frames((0..frames).map(|index| {
            Frame::from_parts(
                RgbaImage::from_pixel(width, height, Rgba([index as u8, 30, 60, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(40, 1),
            )
        }))?;
        drop(encoder);
        Ok(bytes)
    }

    fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let image = DynamicImage::ImageRgb8(image::RgbImage::new(width, height));
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    #[test]
    fn only_still_banner_pictures_of_the_one_size_decode() -> Result<()> {
        let [width, height] = BANNER_PICTURE_SIZE;
        for format in [ImageFormat::Png, ImageFormat::Jpeg] {
            let frames = decode_banner_picture(&encoded(width, height, format))?;
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].buffer().dimensions(), (width, height));
            assert!(decode_banner_picture(&encoded(width + 1, height, format)).is_err());
            assert!(decode_banner_picture(&encoded(height, width, format)).is_err());
            assert!(decode_banner_picture(&encoded(width, height - 1, format)).is_err());
        }
        let png = encoded(width, height, ImageFormat::Png);
        assert!(decode_banner_picture(&png[..png.len() / 2]).is_err());
        assert!(decode_banner_picture(b"not a picture").is_err());
        let mut padded = png.clone();
        padded.resize(IMAGE_PLAINTEXT + 1, 0);
        assert!(decode_banner_picture(&padded).is_err());
        Ok(())
    }

    #[test]
    fn animated_banner_pictures_decode_only_at_four_to_one_within_the_limits() -> Result<()> {
        let frames = decode_banner_picture(&gif(480, 120, 3)?)?;
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[2].buffer().dimensions(), (480, 120));
        let first = decode_banner_first_frame(&gif(480, 120, 3)?)?;
        assert_eq!(first.buffer().dimensions(), (480, 120));
        let [width, height] = BANNER_PICTURE_SIZE;
        assert_eq!(decode_banner_picture(&gif(width, height, 1)?)?.len(), 1);
        let min = BANNER_GIF_MIN_WIDTH;
        assert!(decode_banner_picture(&gif(min, min / 4, 1)?).is_ok());
        // Not 4:1, too small, too big.
        assert!(decode_banner_picture(&gif(480, 121, 1)?).is_err());
        assert!(decode_banner_picture(&gif(120, 480, 1)?).is_err());
        assert!(decode_banner_picture(&gif(min - 4, min / 4 - 1, 1)?).is_err());
        assert!(decode_banner_picture(&gif(width + 4, height + 1, 1)?).is_err());
        // Too many frames, or more decoded memory than an avatar may take.
        assert!(decode_banner_picture(&gif(240, 60, MAX_FRAMES + 1)?).is_err());
        assert!(decode_banner_picture(&gif(width, height, 40)?).is_err());
        let broken = gif(480, 120, 3)?;
        assert!(decode_banner_picture(&broken[..broken.len() / 2]).is_err());
        Ok(())
    }

    #[test]
    fn rejects_hostile_images() -> Result<()> {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(EDGE + 1, 1).write_to(&mut png, ImageFormat::Png)?;
        assert!(decode_profile_image(png.get_ref()).is_err());
        assert!(decode_profile_image(&gif(1, EDGE + 1, 1)?).is_err());
        assert!(decode_profile_image(&gif(1, 1, MAX_FRAMES + 1)?).is_err());
        assert!(decode_profile_image(&gif(EDGE, EDGE, 33)?).is_err());
        assert!(decode_profile_image(b"not an image").is_err());
        let mut oversized = gif(1, 1, 1)?;
        oversized.resize(IMAGE_PLAINTEXT + 1, 0);
        assert!(decode_profile_image(&oversized).is_err());
        Ok(())
    }

    #[test]
    fn decodes_animated_gif_frames_and_delays() -> Result<()> {
        let frames = decode_profile_image(&gif(2, 3, 2)?)?;
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].buffer().dimensions(), (2, 3));
        assert_eq!(frames[1].buffer().get_pixel(0, 0).0, [1, 30, 60, 255]);
        assert_eq!(frames[1].delay(), Delay::from_numer_denom_ms(40, 1));
        let first = decode_profile_first_frame(&gif(2, 3, 2)?)?;
        assert_eq!(first.buffer(), frames[0].buffer());
        Ok(())
    }
}
