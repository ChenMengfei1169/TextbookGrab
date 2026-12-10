//! Turns the downloaded page images into one PDF.
//!
//! The JPEG bytes are embedded as a `DCTDecode` image XObject, so the pages are stored
//! exactly as the platform served them: no re-encoding, no quality loss, no bloat.

use pdf_writer::{Content, Filter, Finish, Name, Pdf, Rect, Ref};

/// A4 width in PostScript points. Page height follows the image aspect ratio.
const A4_WIDTH: f32 = 595.276;

/// Reads the pixel size out of a JPEG's start-of-frame marker.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }

    let mut index = 2usize;
    while index + 9 < bytes.len() {
        if bytes[index] != 0xFF {
            index += 1;
            continue;
        }

        let marker = bytes[index + 1];
        // Restart and standalone markers carry no length field.
        if (0xD0..=0xD9).contains(&marker) || marker == 0x01 {
            index += 2;
            continue;
        }

        let length = ((bytes[index + 2] as usize) << 8) | bytes[index + 3] as usize;
        if length < 2 {
            return None;
        }

        let is_start_of_frame =
            (0xC0..=0xCF).contains(&marker) && marker != 0xC4 && marker != 0xC8 && marker != 0xCC;
        if is_start_of_frame {
            let height = ((bytes[index + 5] as u32) << 8) | bytes[index + 6] as u32;
            let width = ((bytes[index + 7] as u32) << 8) | bytes[index + 8] as u32;
            if width > 0 && height > 0 {
                return Some((width, height));
            }
            return None;
        }

        index += 2 + length;
    }
    None
}

/// Builds a single PDF from the given JPEG pages, in order.
pub fn build_pdf(pages: &[Vec<u8>]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let catalog_id = Ref::new(1);
    let page_tree_id = Ref::new(2);

    let mut next_id = 3i32;
    let mut page_ids: Vec<Ref> = Vec::with_capacity(pages.len());

    for jpeg in pages {
        let Some((pixel_width, pixel_height)) = jpeg_dimensions(jpeg) else {
            continue;
        };

        let page_id = Ref::new(next_id);
        let content_id = Ref::new(next_id + 1);
        let image_id = Ref::new(next_id + 2);
        next_id += 3;

        let page_height = A4_WIDTH * (pixel_height as f32 / pixel_width as f32);

        let mut image = pdf.image_xobject(image_id, jpeg);
        image.width(pixel_width as i32);
        image.height(pixel_height as i32);
        image.color_space().device_rgb();
        image.bits_per_component(8);
        image.filter(Filter::DctDecode);
        image.finish();

        let mut content = Content::new();
        content.save_state();
        content.transform([A4_WIDTH, 0.0, 0.0, page_height, 0.0, 0.0]);
        content.x_object(Name(b"Page"));
        content.restore_state();
        pdf.stream(content_id, &content.finish());

        let mut page = pdf.page(page_id);
        page.parent(page_tree_id);
        page.media_box(Rect::new(0.0, 0.0, A4_WIDTH, page_height));
        // Without this the page has no drawing instructions and renders blank.
        page.contents(content_id);
        {
            let mut resources = page.resources();
            resources.x_objects().pair(Name(b"Page"), image_id);
        }
        page.finish();

        page_ids.push(page_id);
    }

    pdf.pages(page_tree_id)
        .kids(page_ids.iter().copied())
        .count(page_ids.len() as i32);
    pdf.catalog(catalog_id).pages(page_tree_id);
    pdf.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a structurally valid JPEG header. The payload is not decodable, but it is
    /// enough for the two things this module does: read the SOF size and embed the bytes.
    fn synthetic_jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8];
        bytes.extend_from_slice(&[
            0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
            0x00, 0x01, 0x00, 0x00,
        ]);
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        bytes
    }

    #[test]
    fn rejects_non_jpeg_input() {
        assert_eq!(jpeg_dimensions(b"not an image"), None);
        assert_eq!(jpeg_dimensions(&[]), None);
    }

    #[test]
    fn reads_dimensions_from_the_start_of_frame() {
        assert_eq!(
            jpeg_dimensions(&synthetic_jpeg(1303, 1842)),
            Some((1303, 1842))
        );
    }

    #[test]
    fn builds_a_pdf_header_even_without_pages() {
        let bytes = build_pdf(&[]);
        assert!(bytes.starts_with(b"%PDF"));
    }

    /// Regression: pages used to be emitted without `/Contents`, so the PDF had the right
    /// page count and size but every page rendered blank.
    #[test]
    fn each_page_references_its_content_stream() {
        let page = synthetic_jpeg(1200, 1600);
        let bytes = build_pdf(&[page.clone(), page]);
        let text = String::from_utf8_lossy(&bytes);

        assert_eq!(
            text.matches("/Contents").count(),
            2,
            "one content stream per page"
        );
        assert_eq!(text.matches("/DCTDecode").count(), 2, "one image per page");
        assert_eq!(text.matches("/Kids").count(), 1);
        assert!(text.contains("/MediaBox"));
    }
}
