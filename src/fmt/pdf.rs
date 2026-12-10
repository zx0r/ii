//! Pure PDF parser and page rasterizer via `hayro` (`vello_cpu` SIMD).

use hayro::{
    PixmapSettings, RenderCache, RenderSettings,
    hayro_interpret::InterpreterSettings,
    hayro_syntax::{Pdf, PdfData},
    render,
    vello_cpu::color::palette::css::WHITE,
};

use crate::err::Error;

pub struct Doc {
    pdf: Pdf,
}

impl core::fmt::Debug for Doc {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Doc")
            .field("pages", &self.pdf.pages().len())
            .finish()
    }
}

impl Doc {
    /// Parse a PDF byte slice into a zero-copy `PdfData`-backed document.
    ///
    /// # Errors
    /// Returns `Error::PdfDecode` if the PDF is malformed or encrypted with a non-empty password.
    pub fn open(src: &[u8]) -> Result<Self, Error> {
        let pdf = Pdf::new(PdfData::from(src.to_vec())).map_err(|_| Error::PdfDecode)?;
        Ok(Self { pdf })
    }

    #[inline]
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.pdf.pages().len()
    }

    /// Rasterize page `idx` fitted to `max_w` pixels onto an opaque white background.
    ///
    /// # Errors
    /// Returns `Error::PdfDecode` if the page index or dimensions are invalid.
    pub fn render_page<'a>(
        &'a self,
        idx: usize,
        cache: &RenderCache<'a>,
        max_w: u16,
        rgba: &mut Vec<u8>,
    ) -> Result<(u16, u16), Error> {
        let page = self.pdf.pages().get(idx).ok_or(Error::PdfDecode)?;
        let (pw, ph) = page.render_dimensions();
        if !pw.is_finite() || !ph.is_finite() || pw <= 0.0 || ph <= 0.0 {
            return Err(Error::PdfDecode);
        }
        let target_w = f32::from(max_w.clamp(1, 1440));
        let scale = (target_w / pw).min(2048.0 / ph).clamp(0.25, 2.0);
        let pixmap = render(
            page,
            cache,
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            },
        );
        // Opaque WHITE background guarantees a == 255, so premultiplied == straight RGBA8.
        rgba.clear();
        rgba.extend_from_slice(pixmap.data_as_u8_slice());
        Ok((pixmap.width(), pixmap.height()))
    }
}
