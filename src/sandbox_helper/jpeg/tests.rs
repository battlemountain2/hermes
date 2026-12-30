use super::*;

#[test]
fn native_jpeg_defers_cmyk_and_high_precision_frames() {
    for (components, precision, supported) in
        [(3, 8, true), (1, 8, false), (4, 8, false), (3, 12, false)]
    {
        let mut data = vec![0xff, 0xd8, 0xff, 0xc0];
        data.extend_from_slice(&(8 + u16::from(components) * 3).to_be_bytes());
        data.extend_from_slice(&[precision, 0, 16, 0, 16, components]);
        data.resize(data.len() + usize::from(components) * 3, 1);
        assert_eq!(native_frame_supported(&data), supported);
        assert!(!native_frame_supported(&data[..7]));
    }
}

#[test]
fn embedded_jpeg_must_be_large_enough_and_match_the_requested_aspect() {
    assert!(adequate((320, 240), (256, 192)));
    assert!(!adequate((160, 120), (256, 192)));
    assert!(!adequate((320, 120), (256, 192)));
    assert!(!adequate((320, 240), (192, 256)));
    assert!(!adequate((0, 0), (0, 0)));
    assert_eq!(oriented_dimensions(320, 240, 6), (240, 320));
}

#[test]
fn malformed_exif_and_invalid_orientation_fall_back_safely() {
    assert!(exif(b"not a jpeg").is_none());
    assert!(exif(&[0xff, 0xd8, 0xff, 0xe1, 0, 1]).is_none());
    let mut tiff = tiff_header(6, &[]);
    let primary = directory(&tiff, 8).expect("expected test value from directory(&tiff, 8)");
    assert_eq!(orientation(&tiff, primary.0, primary.1), Some(6));
    assert_eq!(directory(&tiff, usize::MAX), None);
    tiff[18..20].copy_from_slice(&9u16.to_le_bytes());
    assert_eq!(orientation(&tiff, primary.0, primary.1), None);
    for length in 0..26 {
        assert!(directory(&tiff[..length], 8).is_none());
    }
}

fn tiff_header(orientation: u16, thumbnail: &[u8]) -> Vec<u8> {
    let mut tiff = b"II*\0".to_vec();
    tiff.extend_from_slice(&8u32.to_le_bytes());
    tiff.extend_from_slice(&1u16.to_le_bytes());
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&orientation.to_le_bytes());
    tiff.extend_from_slice(&0u16.to_le_bytes());
    tiff.extend_from_slice(&26u32.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    for (tag, kind, value) in [
        (0x0112u16, 3u16, orientation as u32),
        (0x0201, 4, 68),
        (0x0202, 4, thumbnail.len() as u32),
    ] {
        tiff.extend_from_slice(&tag.to_le_bytes());
        tiff.extend_from_slice(&kind.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&value.to_le_bytes());
    }
    tiff.extend_from_slice(&0u32.to_le_bytes());
    tiff.extend_from_slice(thumbnail);
    tiff
}

pub(in crate::sandbox_helper) fn jpeg_fixture(
    orientation: u16,
    original: &[u8],
    thumbnail: &[u8],
) -> Vec<u8> {
    let mut payload = b"Exif\0\0".to_vec();
    payload.extend_from_slice(&tiff_header(orientation, thumbnail));
    let mut data = vec![0xff, 0xd8, 0xff, 0xe1];
    data.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    data.extend_from_slice(&payload);
    data.extend_from_slice(&original[2..]);
    data
}

fn pixels(data: &[u8]) -> Pixbuf {
    let loader = PixbufLoader::new();
    loader
        .write(data)
        .expect("expected test value from loader.write(data)");
    loader
        .close()
        .expect("expected test value from loader.close()");
    loader
        .pixbuf()
        .expect("expected test value from loader.pixbuf()")
}

#[test]
#[ignore = "Generated native JPEG benchmark; needs codecs, ImageMagick, bubblewrap and built helper"]
fn generated_native_scaled_jpeg_preserves_orientation_dimensions_and_colors() {
    let directory = crate::sandbox::browser::format_tests::FixtureDirectory::new();
    let original = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 2400, 1600).expect(
        "expected test value from Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 2400, 1600)",
    );
    original.fill(0xc04020ff);
    let corner = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 1200, 800).expect(
        "expected test value from Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 1200, 800)",
    );
    corner.fill(0x20c040ff);
    corner.copy_area(0, 0, 1200, 800, &original, 0, 0);
    let source = original
        .save_to_bufferv("jpeg", &[("quality", "95")])
        .expect("expected test value from original .save_to_bufferv(\"jpeg\", &[(\"quality\", \"95\")])");
    for orientation in 1..=8 {
        let path = directory.0.join(format!("orientation-{orientation}.jpg"));
        std::fs::write(&path, jpeg_fixture(orientation, &source, &[]))
            .expect("write generated fixture");
        let start = std::time::Instant::now();
        let native = pixels(&scaled_render(&path, 1400).expect("Native JPEG preview"));
        let native_time = start.elapsed();
        let start = std::time::Instant::now();
        let reference = pixels(
            &super::super::render_imagemagick(&path, 1400)
                .expect("expected test value from super::super::render_imagemagick(&path, 1400)"),
        );
        eprintln!(
            "JPEG orientation {orientation}: native={native_time:?}, previous={:?}",
            start.elapsed()
        );
        assert_eq!(
            (native.width(), native.height()),
            (reference.width(), reference.height())
        );
        let native_bytes = native.read_pixel_bytes();
        let reference_bytes = reference.read_pixel_bytes();
        for (horizontal, vertical) in [
            (native.width() / 4, native.height() / 4),
            (native.width() * 3 / 4, native.height() * 3 / 4),
        ] {
            let native_offset = vertical as usize * native.rowstride() as usize
                + horizontal as usize * native.n_channels() as usize;
            let reference_offset = vertical as usize * reference.rowstride() as usize
                + horizontal as usize * reference.n_channels() as usize;
            for channel in 0..3 {
                assert!(
                    native_bytes[native_offset + channel]
                        .abs_diff(reference_bytes[reference_offset + channel])
                        <= 8
                );
            }
        }
    }
    let path = directory.0.join("orientation-6.jpg");
    let expected =
        scaled_render(&path, 1400).expect("expected test value from scaled_render(&path, 1400)");
    let pooled = crate::sandbox::parse(
        &path,
        crate::sandbox::ParseOperation::PreviewImage,
        1400,
        &crate::sandbox::Cancellation::default(),
    )
    .expect("expected test value from crate::sandbox::parse( &path, crate::sandbox::ParseOperation::PreviewImage, 1400, &crate::sandbox::Cancellation::default(), )");
    assert_eq!(pooled.data, expected);
    let one_shot = crate::sandbox::parse_one_shot_with_executable(
        &path,
        crate::sandbox::ParseOperation::PreviewImage,
        1400,
        &crate::sandbox::Cancellation::default(),
        &crate::sandbox::helper_executable().expect("expected test value from crate::sandbox::helper_executable()"),
    )
    .expect("expected test value from crate::sandbox::parse_one_shot_with_executable( &path, crate::sandbox::ParseOperation::PreviewImage, 1400, &crate::sandbox::Can...");
    assert_eq!(one_shot.data, expected);
}

#[test]
#[ignore = "Generated JPEG fixture requires JPEG loader and ImageMagick"]
fn generated_jpeg_thumbnail_orientation_quality_fallback_and_timing() {
    let directory = std::env::temp_dir().join(format!("hermes-jpeg-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("create generated fixture directory");
    let path = directory.join("photo.jpg");
    let original = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 2400, 1600).expect(
        "expected test value from Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 2400, 1600)",
    );
    original.fill(0x2040d0ff);
    let source = original
        .save_to_bufferv("jpeg", &[("quality", "90")])
        .expect("expected test value from original .save_to_bufferv(\"jpeg\", &[(\"quality\", \"90\")])");
    let thumbnail_pixels = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 384, 256).expect(
        "expected test value from Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 384, 256)",
    );
    thumbnail_pixels.fill(0xd02040ff);
    let corner = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 192, 128).expect(
        "expected test value from Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 192, 128)",
    );
    corner.fill(0x20d040ff);
    corner.copy_area(0, 0, 192, 128, &thumbnail_pixels, 0, 0);
    let thumbnail_data = thumbnail_pixels
        .save_to_bufferv("jpeg", &[("quality", "90")])
        .expect("expected test value from thumbnail_pixels .save_to_bufferv(\"jpeg\", &[(\"quality\", \"90\")])");
    let matching_original = thumbnail_pixels
        .scale_simple(2400, 1600, gdk_pixbuf::InterpType::Bilinear)
        .expect("expected test value from thumbnail_pixels .scale_simple(2400, 1600, gdk_pixbuf::InterpType::Bilinear)")
        .save_to_bufferv("jpeg", &[("quality", "90")])
        .expect("expected test value from thumbnail_pixels .scale_simple(2400, 1600, gdk_pixbuf::InterpType::Bilinear) .unwrap() .save_to_bufferv(\"jpeg\", &[(\"quality\", \"...");
    for orientation in 1..=8 {
        std::fs::write(
            &path,
            jpeg_fixture(orientation, &matching_original, &thumbnail_data),
        )
        .expect("write generated fixture");
        let result = pixels(&thumbnail(&path, 256).expect("Adequate embedded JPEG"));
        let expected = pixels(
            &super::super::render_imagemagick(&path, 256)
                .expect("expected test value from super::super::render_imagemagick(&path, 256)"),
        );
        let dimensions =
            sniff::image_target_dimensions(expected.width() as u32, expected.height() as u32, 256);
        assert_eq!(
            (result.width(), result.height()),
            (dimensions.0 as i32, dimensions.1 as i32)
        );
        let expected = expected
            .scale_simple(
                result.width(),
                result.height(),
                gdk_pixbuf::InterpType::Bilinear,
            )
            .expect("expected test value from expected .scale_simple( result.width(), result.height(), gdk_pixbuf::InterpType::Bilinear, )");
        let actual_bytes = result.read_pixel_bytes();
        let expected_bytes = expected.read_pixel_bytes();
        for (horizontal, vertical) in [
            (10, 10),
            (result.width() - 10, 10),
            (10, result.height() - 10),
            (result.width() - 10, result.height() - 10),
        ] {
            let actual =
                (vertical * result.rowstride() + horizontal * result.n_channels()) as usize;
            let expected_offset =
                (vertical * expected.rowstride() + horizontal * expected.n_channels()) as usize;
            for channel in 0..3 {
                assert!(
                    (i16::from(actual_bytes[actual + channel])
                        - i16::from(expected_bytes[expected_offset + channel]))
                    .abs()
                        < 12,
                    "Orientation {orientation}"
                );
            }
        }
    }
    std::fs::write(&path, jpeg_fixture(1, &source, &thumbnail_data))
        .expect("write generated fixture");
    let mut fast = Vec::new();
    let mut fallback = Vec::new();
    for _ in 0..3 {
        let start = std::time::Instant::now();
        super::super::render_image(&path, 256)
            .expect("expected test value from super::super::render_image(&path, 256)");
        fast.push(start.elapsed());
        let start = std::time::Instant::now();
        super::super::render_imagemagick(&path, 256)
            .expect("expected test value from super::super::render_imagemagick(&path, 256)");
        fallback.push(start.elapsed());
    }
    eprintln!("JPEG embedded {fast:?}; original ImageMagick {fallback:?}");
    let preview = pixels(
        &super::super::render_image(&path, 1400)
            .expect("expected test value from super::super::render_image(&path, 1400)"),
    );
    assert_eq!(preview.width(), 1400);
    assert_eq!(preview.height(), 933);
    let bytes = preview.read_pixel_bytes();
    assert!(
        bytes[2] > 150 && bytes[0] < 80,
        "Full preview uses the original, not the deliberately red thumbnail"
    );
    let cancelled = crate::sandbox::Cancellation::default();
    cancelled.cancel();
    assert!(
        crate::sandbox::parse(
            &path,
            crate::sandbox::ParseOperation::ThumbnailImage,
            256,
            &cancelled
        )
        .is_err()
    );
    let mut cached_thumbnail = Vec::new();
    for operation in [
        crate::sandbox::ParseOperation::ThumbnailImage,
        crate::sandbox::ParseOperation::PreviewImage,
    ] {
        let start = std::time::Instant::now();
        let first = crate::sandbox::parse(
            &path,
            operation,
            256,
            &crate::sandbox::Cancellation::default(),
        )
        .expect("expected test value from crate::sandbox::parse( &path, operation, 256, &crate::sandbox::Cancellation::default(), )");
        let cold = start.elapsed();
        let start = std::time::Instant::now();
        let warm = crate::sandbox::parse(
            &path,
            operation,
            256,
            &crate::sandbox::Cancellation::default(),
        )
        .expect("expected test value from crate::sandbox::parse( &path, operation, 256, &crate::sandbox::Cancellation::default(), )");
        assert_eq!(first.data, warm.data);
        eprintln!(
            "JPEG sandbox {operation:?}: cold={cold:?}, warm={:?}",
            start.elapsed()
        );
        if operation == crate::sandbox::ParseOperation::ThumbnailImage {
            cached_thumbnail = first.data;
        }
    }
    let tiny = thumbnail_pixels
        .scale_simple(96, 64, gdk_pixbuf::InterpType::Bilinear)
        .expect("expected test value from thumbnail_pixels .scale_simple(96, 64, gdk_pixbuf::InterpType::Bilinear)")
        .save_to_bufferv("jpeg", &[])
        .expect("expected test value from thumbnail_pixels .scale_simple(96, 64, gdk_pixbuf::InterpType::Bilinear) .unwrap() .save_to_bufferv(\"jpeg\", &[])");
    std::fs::write(&path, jpeg_fixture(1, &source, &tiny)).expect("write generated fixture");
    assert!(thumbnail(&path, 256).is_none());
    let fallback = pixels(
        &super::super::render_image(&path, 256)
            .expect("expected test value from super::super::render_image(&path, 256)"),
    );
    assert!(fallback.read_pixel_bytes()[2] > 150);
    let refreshed = crate::sandbox::parse(
        &path,
        crate::sandbox::ParseOperation::ThumbnailImage,
        256,
        &crate::sandbox::Cancellation::default(),
    )
    .expect("expected test value from crate::sandbox::parse( &path, crate::sandbox::ParseOperation::ThumbnailImage, 256, &crate::sandbox::Cancellation::default(), )");
    assert_ne!(
        cached_thumbnail, refreshed.data,
        "Replacing the source invalidates cached thumbnails"
    );
    std::fs::write(&path, &source).expect("write generated fixture");
    assert!(thumbnail(&path, 256).is_none());
    let large = Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 3600, 2400).expect(
        "expected test value from Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 3600, 2400)",
    );
    large.fill(0x2040d0ff);
    let large_data = large.save_to_bufferv("jpeg", &[("quality", "90")]).expect(
        "expected test value from large.save_to_bufferv(\"jpeg\", &[(\"quality\", \"90\")])",
    );
    std::fs::write(&path, jpeg_fixture(1, &large_data, &thumbnail_data))
        .expect("write generated fixture");
    assert!(sniff::exceeds_decoded_frame_budget(3600, 2400));
    assert!(thumbnail(&path, 256).is_some());
    let large_preview = pixels(
        &super::super::render_image(&path, 1400)
            .expect("expected test value from super::super::render_image(&path, 1400)"),
    );
    assert_eq!(large_preview.width(), 1400);
    assert!(
        large_preview.read_pixel_bytes()[2] > 150,
        "Over-budget JPEG previews still use bounded original-image decoding"
    );
    std::fs::remove_dir_all(directory).expect("remove generated fixture");
}

/// Times the whole thumbnail path (sandboxed worker pool included) over real photos.
/// `HERMES_JPEG_SAMPLE` names a text file with one path per line.
#[test]
#[ignore = "Reads a caller-supplied photo list; needs bubblewrap and a built release helper"]
fn sampled_photo_library_thumbnail_timing() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let Some(list) = std::env::var_os("HERMES_JPEG_SAMPLE") else {
        return;
    };
    let list = std::fs::read_to_string(list).expect("read the photo list");
    let photos: Vec<&Path> = list.lines().map(Path::new).collect();
    for photo in &photos {
        let _warm = std::fs::read(photo);
    }
    let workers: usize = std::env::var("HERMES_JPEG_WORKERS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1);
    let next = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let start = std::time::Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while let Some(photo) = photos.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let result = crate::sandbox::parse(
                        photo,
                        crate::sandbox::ParseOperation::ThumbnailImage,
                        256,
                        &crate::sandbox::Cancellation::default(),
                    );
                    if let Err(error) = result {
                        eprintln!("failed: {error}");
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "{} photos, {workers} worker(s): {elapsed:.0} ms total, {:.1} ms each, {} without a thumbnail",
        photos.len(),
        elapsed / photos.len().max(1) as f64,
        failed.load(Ordering::Relaxed)
    );
}
/// Encodes a picture whose top left quarter is green on red, so any wrong turn or flip shows.
fn encoded_photo(
    width: usize,
    height: usize,
    configure: impl FnOnce(&mut turbojpeg::Compressor),
) -> Vec<u8> {
    let mut frame = Vec::with_capacity(width * height * 3);
    for vertical in 0..height {
        for horizontal in 0..width {
            let corner = horizontal < width / 2 && vertical < height / 2;
            frame.extend_from_slice(if corner {
                &[32, 192, 64]
            } else {
                &[192, 64, 32]
            });
        }
    }
    let mut compressor = turbojpeg::Compressor::new().expect("create the fixture encoder");
    configure(&mut compressor);
    compressor
        .compress_to_vec(turbojpeg::Image {
            pixels: &frame[..],
            width,
            pitch: width * 3,
            height,
            format: turbojpeg::PixelFormat::RGB,
        })
        .expect("encode the fixture")
}

struct Photo(std::path::PathBuf);

impl Photo {
    fn new(name: &str, data: &[u8]) -> Self {
        let path = std::env::temp_dir().join(format!("hermes-{name}-{}.jpg", std::process::id()));
        std::fs::write(&path, data).expect("write the fixture");
        Self(path)
    }

    fn thumbnail(&self) -> Option<Vec<u8>> {
        scaled_render(&self.0, 256)
    }
}

impl Drop for Photo {
    fn drop(&mut self) {
        let _removed = std::fs::remove_file(&self.0);
    }
}

fn decoded_png(data: &[u8]) -> (png::Info<'static>, Vec<u8>) {
    let mut reader = png::Decoder::new(std::io::Cursor::new(data))
        .read_info()
        .expect("read the thumbnail header");
    let mut frame = vec![0; reader.output_buffer_size().expect("bounded thumbnail")];
    reader
        .next_frame(&mut frame)
        .expect("decode the thumbnail pixels");
    (reader.info().clone(), frame)
}

fn green_quarters(info: &png::Info<'_>, frame: &[u8]) -> Vec<(bool, bool)> {
    let (width, height) = (info.width as usize, info.height as usize);
    let mut found = Vec::new();
    for (right, below) in [(false, false), (true, false), (false, true), (true, true)] {
        let horizontal = if right { width * 3 / 4 } else { width / 4 };
        let vertical = if below { height * 3 / 4 } else { height / 4 };
        let pixel = &frame[(vertical * width + horizontal) * 3..][..3];
        let green = pixel[1] > pixel[0];
        let expected: [u8; 3] = if green { [32, 192, 64] } else { [192, 64, 32] };
        for (actual, expected) in pixel.iter().zip(expected) {
            assert!(actual.abs_diff(expected) <= 6, "colors survive: {pixel:?}");
        }
        if green {
            found.push((right, below));
        }
    }
    found
}

#[test]
fn scaled_thumbnail_applies_every_exif_orientation() {
    let source = encoded_photo(1200, 800, |_| {});
    for (orientation, quarter) in [
        (1, (false, false)),
        (2, (true, false)),
        (3, (true, true)),
        (4, (false, true)),
        (5, (false, false)),
        (6, (true, false)),
        (7, (true, true)),
        (8, (false, true)),
    ] {
        let photo = Photo::new(
            &format!("orientation-{orientation}"),
            &jpeg_fixture(orientation, &source, &[]),
        );
        let (info, frame) = decoded_png(&photo.thumbnail().expect("scaled thumbnail"));
        let expected = if orientation >= 5 {
            (171, 256)
        } else {
            (256, 171)
        };
        assert_eq!(
            (info.width, info.height),
            expected,
            "orientation {orientation}"
        );
        assert_eq!(
            green_quarters(&info, &frame),
            [quarter],
            "orientation {orientation}"
        );
    }
}

#[test]
fn photos_over_the_full_frame_budget_get_a_sharp_thumbnail() {
    assert!(sniff::exceeds_decoded_frame_budget(4032, 3024));
    let photo = Photo::new("large", &encoded_photo(4032, 3024, |_| {}));
    let png = super::super::render_image(&photo.0, 256).expect("thumbnail of a 12 MP photo");
    let (info, frame) = decoded_png(&png);
    assert_eq!((info.width, info.height), (256, 192));
    assert_eq!(green_quarters(&info, &frame), [(false, false)]);

    let preview = super::super::render_image(&photo.0, 1400).expect("preview of a 12 MP photo");
    let (info, frame) = decoded_png(&preview);
    assert_eq!((info.width, info.height), (1400, 1050));
    assert_eq!(green_quarters(&info, &frame), [(false, false)]);
}

#[test]
fn progressive_and_small_photos_decode_without_upscaling() {
    let progressive = encoded_photo(1200, 800, |compressor| {
        compressor
            .set_progressive(true)
            .expect("progressive fixture");
    });
    let photo = Photo::new("progressive", &progressive);
    let (info, frame) = decoded_png(&photo.thumbnail().expect("progressive thumbnail"));
    assert_eq!((info.width, info.height), (256, 171));
    assert_eq!(green_quarters(&info, &frame), [(false, false)]);

    let photo = Photo::new("small", &encoded_photo(90, 60, |_| {}));
    let (info, _) = decoded_png(&photo.thumbnail().expect("small thumbnail"));
    assert_eq!((info.width, info.height), (90, 60));
}

#[test]
fn unusual_and_damaged_photos_are_left_to_the_fallback() {
    let source = encoded_photo(1200, 800, |_| {});
    for length in [0, 2, 3, 40, source.len() / 3, source.len() - 2] {
        let photo = Photo::new(&format!("truncated-{length}"), &source[..length]);
        assert!(photo.thumbnail().is_none(), "{length} bytes");
    }

    let cmyk = vec![90; 64 * 64 * 4];
    let cmyk = turbojpeg::Compressor::new()
        .and_then(|mut compressor| {
            compressor.set_colorspace(turbojpeg::Colorspace::CMYK)?;
            compressor.compress_to_vec(turbojpeg::Image {
                pixels: &cmyk[..],
                width: 64,
                pitch: 64 * 4,
                height: 64,
                format: turbojpeg::PixelFormat::CMYK,
            })
        })
        .expect("CMYK fixture");
    assert!(Photo::new("cmyk", &cmyk).thumbnail().is_none());

    // Orientation 9 does not exist.
    let invalid = jpeg_fixture(9, &source, &[]);
    assert!(Photo::new("orientation", &invalid).thumbnail().is_none());
}

#[test]
fn a_header_claiming_an_enormous_frame_is_refused_before_decoding() {
    let mut source = encoded_photo(64, 64, |_| {});
    let frame = source
        .windows(2)
        .position(|marker| marker == [0xff, 0xc0])
        .expect("baseline frame header");
    source[frame + 5..frame + 9].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]);
    assert!(Photo::new("enormous", &source).thumbnail().is_none());
}

#[test]
fn color_profile_is_rebuilt_from_its_numbered_parts_and_kept() {
    let source = encoded_photo(1200, 800, |_| {});
    let with_parts = |parts: &[(u8, u8, &[u8])]| {
        let mut data = source[..2].to_vec();
        for (number, count, body) in parts {
            data.extend_from_slice(&[0xff, 0xe2]);
            data.extend_from_slice(&((body.len() + 16) as u16).to_be_bytes());
            data.extend_from_slice(b"ICC_PROFILE\0");
            data.extend_from_slice(&[*number, *count]);
            data.extend_from_slice(body);
        }
        data.extend_from_slice(&source[2..]);
        data
    };
    let split = with_parts(&[(2, 2, b"profile"), (1, 2, b"display ")]);
    assert_eq!(
        color_profile(&split).as_deref(),
        Some(&b"display profile"[..])
    );
    let (info, _) = decoded_png(&Photo::new("icc", &split).thumbnail().expect("thumbnail"));
    assert_eq!(info.icc_profile.as_deref(), Some(&b"display profile"[..]));

    assert_eq!(color_profile(&source), None);
    assert_eq!(color_profile(&with_parts(&[(1, 2, b"display ")])), None);
    assert_eq!(
        color_profile(&with_parts(&[(1, 1, b"a"), (1, 1, b"b")])),
        None
    );
}
