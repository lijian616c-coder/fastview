//! Windows.Data.Pdf 原生内存流缩略图渲染器（零临时文件、零文件占用）

#[cfg(windows)]
pub fn render_pdf_thumbnail(bytes: &[u8], max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    use windows::Data::Pdf::{PdfDocument, PdfPageRenderOptions};
    use windows::Graphics::Imaging::BitmapEncoder;
    use windows::Storage::Streams::{DataReader, DataWriter, InMemoryRandomAccessStream};
    use windows::UI::Color;
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

    struct RoGuard(bool);
    impl Drop for RoGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { RoUninitialize() };
            }
        }
    }

    let ro_ok = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
    let _ro = RoGuard(ro_ok);

    // 1. 将内存中的 PDF 字节写入 WinRT InMemoryRandomAccessStream
    let pdf_stream = InMemoryRandomAccessStream::new().map_err(|e| e.to_string())?;
    {
        let out_stream = pdf_stream.GetOutputStreamAt(0).map_err(|e| e.to_string())?;
        let writer = DataWriter::CreateDataWriter(&out_stream).map_err(|e| e.to_string())?;
        writer.WriteBytes(bytes).map_err(|e| e.to_string())?;
        writer
            .StoreAsync()
            .map_err(|e| e.to_string())?
            .join()
            .map_err(|e| e.to_string())?;
        writer
            .FlushAsync()
            .map_err(|e| e.to_string())?
            .join()
            .map_err(|e| e.to_string())?;
        let _ = writer.DetachStream();
    }
    pdf_stream.Seek(0).map_err(|e| e.to_string())?;

    // 2. 加载文档并取第 1 页（加密文档直接返回 Err，避免弹框阻塞资源管理器）
    let doc = PdfDocument::LoadFromStreamAsync(&pdf_stream)
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|e| e.to_string())?;

    if doc.PageCount().map_err(|e| e.to_string())? == 0 {
        return Err("PDF 无有效页面".to_string());
    }

    let page = doc.GetPage(0).map_err(|e| e.to_string())?;
    let sz = page.Size().map_err(|e| e.to_string())?;
    let lw = sz.Width.max(1.0);
    let lh = sz.Height.max(1.0);
    let scale = (max_dim.max(16) as f32) / lw.max(lh);
    let dst_w = (lw * scale).round().clamp(1.0, max_dim as f32) as u32;
    let dst_h = (lh * scale).round().clamp(1.0, max_dim as f32) as u32;

    let options = PdfPageRenderOptions::new().map_err(|e| e.to_string())?;
    options.SetDestinationWidth(dst_w).map_err(|e| e.to_string())?;
    options.SetDestinationHeight(dst_h).map_err(|e| e.to_string())?;
    options
        .SetBackgroundColor(Color {
            A: 255,
            R: 255,
            G: 255,
            B: 255,
        })
        .map_err(|e| e.to_string())?;
    options
        .SetIsIgnoringHighContrast(true)
        .map_err(|e| e.to_string())?;

    let use_bmp = BitmapEncoder::BmpEncoderId()
        .and_then(|guid| options.SetBitmapEncoderId(guid))
        .is_ok();

    let out_stream = InMemoryRandomAccessStream::new().map_err(|e| e.to_string())?;
    page.RenderWithOptionsToStreamAsync(&out_stream, &options)
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|e| e.to_string())?;
    let _ = page.Close();

    let size_u64 = out_stream.Size().map_err(|e| e.to_string())?;
    let size_u32 = u32::try_from(size_u64).map_err(|_| "PDF 渲染缓冲超限".to_string())?;
    if size_u32 == 0 {
        return Err("PDF 渲染结果为空".to_string());
    }

    let in_stream = out_stream.GetInputStreamAt(0).map_err(|e| e.to_string())?;
    let reader = DataReader::CreateDataReader(&in_stream).map_err(|e| e.to_string())?;
    reader
        .LoadAsync(size_u32)
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|e| e.to_string())?;
    let mut raw_bytes = vec![0u8; size_u32 as usize];
    reader.ReadBytes(&mut raw_bytes).map_err(|e| e.to_string())?;
    let _ = reader.DetachStream();

    let fmt = if use_bmp {
        image::ImageFormat::Bmp
    } else {
        image::ImageFormat::Png
    };
    let decoded = image::load_from_memory_with_format(&raw_bytes, fmt)
        .or_else(|_| image::load_from_memory(&raw_bytes))
        .map_err(|e| e.to_string())?;
    let rgba_img = decoded.to_rgba8();
    let (w, h) = rgba_img.dimensions();
    let mut rgba = rgba_img.into_raw();
    if use_bmp {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
    Ok((w, h, rgba))
}

#[cfg(not(windows))]
pub fn render_pdf_thumbnail(_bytes: &[u8], _max_dim: u32) -> Result<(u32, u32, Vec<u8>), String> {
    Err("非 Windows 平台".to_string())
}
