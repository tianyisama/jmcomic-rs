use anyhow::{Context, Result, bail, ensure};
use image::{GenericImageView, ImageDecoder};
use libloading::Library;
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use tempfile::NamedTempFile;

#[derive(Clone)]
pub struct Qpdf(Arc<Library>);
struct Document<'a> {
    library: &'a Library,
    raw: *mut c_void,
}
impl Drop for Document<'_> {
    fn drop(&mut self) {
        // Each handle belongs to one call on one blocking thread; the library outlives it.
        unsafe {
            if let Ok(f) = self
                .library
                .get::<unsafe extern "C" fn(*mut *mut c_void)>(b"qpdf_cleanup")
            {
                f(&mut self.raw);
            }
        }
    }
}
impl Qpdf {
    pub fn load(root: &Path) -> Result<Self> {
        let configured = std::env::var_os("JM_QPDF_LIBRARY").map(PathBuf::from);
        let mut candidates = vec![];
        if let Some(path) = configured {
            candidates.push(crate::config::absolute(root, path));
        } else {
            for folder in [root.join("native"), root.join("lib")] {
                if let Ok(entries) = std::fs::read_dir(folder) {
                    candidates.extend(entries.flatten().map(|e| e.path()).filter(|p| {
                        let name = p.file_name().unwrap().to_string_lossy();
                        if cfg!(windows) {
                            name.starts_with("qpdf") && name.ends_with(".dll")
                        } else {
                            name == "libqpdf.so"
                                || name.starts_with("libqpdf.so.")
                                || name == "libqpdf.dylib"
                        }
                    }));
                }
            }
            if cfg!(windows) {
                candidates.push(PathBuf::from("qpdf.dll"));
            } else if cfg!(target_os = "macos") {
                candidates.push(PathBuf::from("libqpdf.dylib"));
            } else {
                candidates.extend(
                    [
                        "libqpdf.so",
                        "libqpdf.so.30",
                        "libqpdf.so.29",
                        "libqpdf.so.28",
                        "libqpdf.so.31",
                        "libqpdf.so.32",
                    ]
                    .map(PathBuf::from),
                );
            }
        }
        for path in candidates {
            let path = std::fs::canonicalize(&path).unwrap_or(path);
            // Only explicit/configured native-library paths are loaded, never upstream input.
            let loaded = unsafe {
                #[cfg(windows)]
                {
                    libloading::os::windows::Library::load_with_flags(
                        &path,
                        if path.is_absolute() { 0x1100 } else { 0x1000 },
                    )
                    .map(Library::from)
                }
                #[cfg(not(windows))]
                {
                    Library::new(&path)
                }
            };
            if let Ok(library) = loaded {
                unsafe {
                    library.get::<unsafe extern "C" fn() -> *mut c_void>(b"qpdf_init")?;
                }
                return Ok(Self(Arc::new(library)));
            }
        }
        bail!(
            "未找到 QPDF 动态库。Linux 可安装 qpdf 软件包；也可将动态库放入 native/ 或设置 JM_QPDF_LIBRARY"
        )
    }
    fn document(&self, path: &Path, password: &str) -> Result<Document<'_>> {
        unsafe {
            let raw =
                self.0
                    .get::<unsafe extern "C" fn() -> *mut c_void>(b"qpdf_init")?();
            ensure!(!raw.is_null(), "qpdf_init failed");
            let doc = Document {
                library: &self.0,
                raw,
            };
            self.0
                .get::<unsafe extern "C" fn(*mut c_void, c_int)>(b"qpdf_set_suppress_warnings")?(
                raw, 1,
            );
            let filename = native_filename(path)?;
            let password = CString::new(password)?;
            let code = self.0.get::<unsafe extern "C" fn(
                *mut c_void,
                *const c_char,
                *const c_char,
            ) -> c_int>(b"qpdf_read")?(
                raw, filename.as_ptr(), password.as_ptr()
            );
            doc.check(code)?;
            Ok(doc)
        }
    }
    pub fn validate(&self, path: &Path, password: &str, pages: usize) -> Result<()> {
        let doc = self.document(path, password)?;
        unsafe {
            let count = self
                .0
                .get::<unsafe extern "C" fn(*mut c_void) -> c_int>(b"qpdf_get_num_pages")?(
                doc.raw
            );
            let encrypted = self
                .0
                .get::<unsafe extern "C" fn(*mut c_void) -> c_int>(b"qpdf_is_encrypted")?(
                doc.raw
            ) != 0;
            ensure!(
                count > 0 && count as usize == pages && encrypted != password.is_empty(),
                "PDF 页数或加密状态不匹配"
            );
        }
        Ok(())
    }
    fn encrypt(&self, input: &Path, output: &Path, password: &str) -> Result<()> {
        let doc = self.document(input, "")?;
        let filename = native_filename(output)?;
        let password = CString::new(password)?;
        unsafe {
            let code = self
                .0
                .get::<unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int>(
                    b"qpdf_init_write",
                )?(doc.raw, filename.as_ptr());
            doc.check(code)?;
            type Encrypt = unsafe extern "C" fn(
                *mut c_void,
                *const c_char,
                *const c_char,
                c_int,
                c_int,
                c_int,
                c_int,
                c_int,
                c_int,
                c_int,
                c_int,
            );
            // R6 / AES-256, with the same user/owner password and permissions as pikepdf.
            self.0
                .get::<Encrypt>(b"qpdf_set_r6_encryption_parameters2")?(
                doc.raw,
                password.as_ptr(),
                password.as_ptr(),
                1,
                1,
                1,
                1,
                1,
                1,
                0,
                1,
            );
            doc.check(self.0.get::<unsafe extern "C" fn(*mut c_void) -> c_int>(
                b"qpdf_write",
            )?(doc.raw))?;
        }
        Ok(())
    }
}
fn native_filename(path: &Path) -> Result<CString> {
    // Windows' canonical path includes the extended-length prefix needed by QPDF's C API.
    let path = std::fs::canonicalize(path)?;
    Ok(CString::new(path.to_string_lossy().as_bytes())?)
}
impl Document<'_> {
    fn check(&self, code: c_int) -> Result<()> {
        if code & 2 == 0 {
            return Ok(());
        }
        unsafe {
            let error = self
                .library
                .get::<unsafe extern "C" fn(*mut c_void) -> *mut c_void>(b"qpdf_get_error")?(
                self.raw,
            );
            let message =
                self.library
                    .get::<unsafe extern "C" fn(*mut c_void, *mut c_void) -> *const c_char>(
                        b"qpdf_get_error_full_text",
                    )?(self.raw, error);
            if message.is_null() {
                bail!("QPDF error {code}");
            }
            bail!("{}", CStr::from_ptr(message).to_string_lossy())
        }
    }
}

fn orientation(path: &Path) -> u32 {
    File::open(path)
        .ok()
        .and_then(|f| {
            exif::Reader::new()
                .read_from_container(&mut BufReader::new(f))
                .ok()
        })
        .and_then(|e| {
            e.get_field(exif::Tag::Orientation, exif::In::PRIMARY)
                .and_then(|v| v.value.get_uint(0))
        })
        .unwrap_or(1)
}
pub fn display_size(path: &Path) -> Result<(u32, u32)> {
    let (w, h) = image::image_dimensions(path)?;
    Ok(if (5..=8).contains(&orientation(path)) {
        (h, w)
    } else {
        (w, h)
    })
}
pub fn encode_jpeg(image: &image::RgbImage, path: &Path, quality: u8) -> Result<()> {
    let (w, h) = image.dimensions();
    ensure!(w <= 65535 && h <= 65535, "JPEG 尺寸超出范围");
    let mut output = BufWriter::new(File::create(path)?);
    let mut encoder = jpeg_encoder::Encoder::new(&mut output, quality);
    encoder.set_sampling_factor(if quality >= 95 {
        jpeg_encoder::SamplingFactor::F_1_1
    } else {
        jpeg_encoder::SamplingFactor::F_2_2
    });
    encoder.encode(
        image.as_raw(),
        w as u16,
        h as u16,
        jpeg_encoder::ColorType::Rgb,
    )?;
    output.flush()?;
    Ok(())
}
fn jpeg_components(path: &Path) -> Result<u8> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut soi = [0; 2];
    reader.read_exact(&mut soi)?;
    ensure!(soi == [255, 216], "not JPEG");
    loop {
        let mut b = [0];
        reader.read_exact(&mut b)?;
        if b[0] != 255 {
            continue;
        }
        while b[0] == 255 {
            reader.read_exact(&mut b)?;
        }
        let marker = b[0];
        ensure!(marker != 0xda && marker != 0xd9, "JPEG missing dimensions");
        let mut length = [0; 2];
        reader.read_exact(&mut length)?;
        let length = u16::from_be_bytes(length) as i64;
        ensure!(length >= 2, "bad JPEG marker");
        if matches!(marker,0xc0..=0xc3|0xc5..=0xc7|0xc9..=0xcb|0xcd..=0xcf) {
            let mut sof = [0; 6];
            reader.read_exact(&mut sof)?;
            return Ok(sof[5]);
        }
        reader.seek(SeekFrom::Current(length - 2))?;
    }
}
struct Jpeg {
    path: PathBuf,
    w: u32,
    h: u32,
    gray: bool,
    _temp: Option<NamedTempFile>,
}
fn prepare_jpeg(path: &Path, dir: &Path) -> Result<Jpeg> {
    let (w, h) = image::image_dimensions(path)?;
    let ori = orientation(path);
    if let Ok(components) = jpeg_components(path) {
        if (components == 1 || components == 3) && ori == 1 {
            return Ok(Jpeg {
                path: path.into(),
                w,
                h,
                gray: components == 1,
                _temp: None,
            });
        }
    }
    let mut image = image::open(path)?;
    image.apply_orientation(
        image::metadata::Orientation::from_exif(ori as u8)
            .unwrap_or(image::metadata::Orientation::NoTransforms),
    );
    let (w, h) = image.dimensions();
    let rgb = if image.color().has_alpha() {
        let rgba = image.into_rgba8();
        image::RgbImage::from_fn(w, h, |x, y| {
            let p = rgba.get_pixel(x, y).0;
            let a = p[3] as u32;
            image::Rgb([0, 1, 2].map(|i| ((p[i] as u32 * a + 255 * (255 - a) + 127) / 255) as u8))
        })
    } else {
        image.into_rgb8()
    };
    let temporary = tempfile::Builder::new()
        .prefix(".jmapi-image-")
        .suffix(".jpg")
        .tempfile_in(dir)?;
    encode_jpeg(&rgb, temporary.path(), 95)?;
    Ok(Jpeg {
        path: temporary.path().into(),
        w,
        h,
        gray: false,
        _temp: Some(temporary),
    })
}
struct Writer {
    out: BufWriter<File>,
    position: u64,
    offsets: Vec<u64>,
}
impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.out.write(buf)?;
        self.position += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}
impl Writer {
    fn object(&mut self, body: &str) -> Result<()> {
        let id = self.offsets.len();
        self.offsets.push(self.position);
        write!(self, "{id} 0 obj\n{body}\nendobj\n")?;
        Ok(())
    }
}
fn page_size(w: u32, h: u32) -> (f64, f64) {
    let scale = 1.0f64.min(14400.0 / w.max(h) as f64);
    (w as f64 * scale, h as f64 * scale)
}
fn write_plain(images: &[PathBuf], output: &Path, cover: bool) -> Result<()> {
    ensure!(!images.is_empty(), "没有可用于生成 PDF 的图片");
    let first_size = if cover {
        Some(display_size(&images[1])?)
    } else {
        None
    };
    let mut out = Writer {
        out: BufWriter::with_capacity(1024 * 1024, File::create(output)?),
        position: 0,
        offsets: vec![0],
    };
    out.write_all(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n")?;
    out.object("<< /Type /Catalog /Pages 2 0 R >>")?;
    let kids = (0..images.len())
        .map(|i| format!("{} 0 R", 3 + i * 3))
        .collect::<Vec<_>>()
        .join(" ");
    out.object(&format!(
        "<< /Type /Pages /Count {} /Kids [{kids}] >>",
        images.len()
    ))?;
    for (i, path) in images.iter().enumerate() {
        let jpeg = prepare_jpeg(path, output.parent().unwrap())?;
        let (pw, ph) = if i == 0 {
            first_size
                .map(|(w, h)| page_size(w, h))
                .unwrap_or_else(|| page_size(jpeg.w, jpeg.h))
        } else {
            page_size(jpeg.w, jpeg.h)
        };
        let scale = (pw / jpeg.w as f64).min(ph / jpeg.h as f64);
        let (dw, dh) = (jpeg.w as f64 * scale, jpeg.h as f64 * scale);
        let (x, y) = ((pw - dw) / 2.0, (ph - dh) / 2.0);
        out.object(&format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {pw:.4} {ph:.4}] /Resources << /XObject << /Im0 {} 0 R >> >> /Contents {} 0 R >>",4+i*3,5+i*3))?;
        let length = std::fs::metadata(&jpeg.path)?.len();
        let image_id = out.offsets.len();
        out.offsets.push(out.position);
        let colors = if jpeg.gray {
            "/DeviceGray"
        } else {
            "/DeviceRGB"
        };
        write!(
            out,
            "{image_id} 0 obj\n<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {colors} /BitsPerComponent 8 /Filter /DCTDecode /Length {length} >>\nstream\n",
            jpeg.w, jpeg.h
        )?;
        std::io::copy(&mut File::open(&jpeg.path)?, &mut out)?;
        out.write_all(b"\nendstream\nendobj\n")?;
        let background = if i == 0 && cover {
            format!("1 1 1 rg\n0 0 {pw:.4} {ph:.4} re\nf\n")
        } else {
            String::new()
        };
        let content = format!("q\n{background}{dw:.4} 0 0 {dh:.4} {x:.4} {y:.4} cm\n/Im0 Do\nQ\n");
        out.object(&format!(
            "<< /Length {} >>\nstream\n{content}endstream",
            content.len()
        ))?;
    }
    let xref = out.position;
    let count = out.offsets.len();
    write!(out, "xref\n0 {count}\n0000000000 65535 f \n")?;
    for i in 1..count {
        let offset = out.offsets[i];
        writeln!(out, "{offset:010} 00000 n ")?;
    }
    write!(
        out,
        "trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
    )?;
    out.flush()?;
    out.out.get_ref().sync_all()?;
    Ok(())
}
pub fn build(
    qpdf: &Qpdf,
    images: &[PathBuf],
    destination: &Path,
    password: &str,
    cover: bool,
) -> Result<()> {
    let dir = destination.parent().context("PDF parent")?;
    std::fs::create_dir_all(dir)?;
    let dir = std::fs::canonicalize(dir)?;
    let raw = tempfile::Builder::new()
        .prefix(".building-")
        .suffix(".pdf")
        .tempfile_in(&dir)?
        .into_temp_path();
    write_plain(images, &raw, cover)?;
    let final_file = if password.is_empty() {
        raw
    } else {
        let encrypted = tempfile::Builder::new()
            .prefix(".encrypted-")
            .suffix(".pdf")
            .tempfile_in(&dir)?
            .into_temp_path();
        qpdf.encrypt(&raw, &encrypted, password)?;
        encrypted
    };
    qpdf.validate(&final_file, password, images.len())?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&final_file)?
        .sync_all()?;
    final_file.persist(crate::config::native_path(destination)?)?;
    Ok(())
}
pub fn randomize(
    qpdf: &Qpdf,
    path: &Path,
    count: usize,
    password: &str,
    pages: usize,
) -> Result<()> {
    let mut input = File::open(path)?;
    let size = input.metadata()?.len();
    let tail_len = size.min(8 * 1024 * 1024 + 65536);
    input.seek(SeekFrom::Start(size - tail_len))?;
    let mut tail = vec![0; tail_len as usize];
    input.read_exact(&mut tail)?;
    let eof = tail
        .windows(5)
        .rposition(|s| s == b"%%EOF")
        .context("missing PDF EOF")?;
    let mut start = eof;
    while start > 0 && tail[start - 1] == b'\n' {
        let line_start = tail[..start - 1]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |p| p + 1);
        let line = &tail[line_start..start - 1];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let token = line.strip_prefix(b"% jmapi-noop-");
        if !token.is_some_and(|t| t.len() == 32 && t.iter().all(u8::is_ascii_hexdigit)) {
            break;
        }
        start = line_start;
    }
    let prefix_len = size - tail_len + start as u64;
    let mut output = tempfile::Builder::new()
        .prefix(".random-")
        .suffix(".pdf")
        .tempfile_in(std::fs::canonicalize(path.parent().unwrap())?)?;
    input.seek(SeekFrom::Start(0))?;
    std::io::copy(&mut (&mut input).take(prefix_len), &mut output)?;
    if start > 0 && tail[start - 1] != b'\n' {
        output.write_all(b"\n")?;
    }
    for _ in 0..count {
        writeln!(
            output,
            "% jmapi-noop-{}",
            hex::encode(rand::random::<[u8; 16]>())
        )?;
    }
    output.write_all(&tail[eof..])?;
    output.flush()?;
    output.as_file().sync_all()?;
    drop(input);
    let output = output.into_temp_path();
    qpdf.validate(&output, password, pages)?;
    output.persist(crate::config::native_path(path)?)?;
    Ok(())
}

pub fn decode_image(bytes: &[u8], destination: &Path, num: u32) -> Result<()> {
    let image = image::load_from_memory(bytes)?.into_rgb8();
    let (w, h) = image.dimensions();
    ensure!(num == 0 || h >= num, "图片高度小于分割数");
    let decoded = if num == 0 {
        image
    } else {
        let mut out = image::RgbImage::new(w, h);
        let over = h % num;
        let rows = h / num;
        let stride = w as usize * 3;
        for i in 0..num {
            let length = rows + if i == 0 { over } else { 0 };
            let src = h - rows * (i + 1) - over;
            let dst = rows * i + if i == 0 { 0 } else { over };
            out.as_mut()[dst as usize * stride..(dst + length) as usize * stride].copy_from_slice(
                &image.as_raw()[src as usize * stride..(src + length) as usize * stride],
            );
        }
        out
    };
    encode_jpeg(&decoded, destination, 75)
}
pub fn verify_image(path: &Path) -> Result<()> {
    let decoder = image::ImageReader::open(path)?
        .with_guessed_format()?
        .into_decoder()?;
    let (w, h) = decoder.dimensions();
    ensure!(w > 0 && h > 0, "invalid image");
    Ok(())
}
