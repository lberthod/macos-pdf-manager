#![no_main]

use libfuzzer_sys::fuzz_target;
use pdf_core::interp::Interpreter;

// Comme `parse_document.rs`, mais va jusqu'au rendu CPU (`pdf-render`) des
// premières pages — couvre en plus l'interpréteur de flux de contenu, la
// résolution de polices (TrueType/CFF/CID, y compris la substitution
// système) et le décodage d'image (JPEG/filtres), le tout par-dessus le
// parsing déjà couvert par `parse_document.rs`. Plus lent (rasterisation
// réelle), donc limité aux deux premières pages plutôt qu'à tout le
// document : la deuxième suffit à couvrir ce qui dépend de l'état partagé
// entre pages (caches de polices et d'images, arbre de pages hérité).
// `render_page_rotated` plutôt que `render_page` : c'est l'appel de la
// visionneuse, et `/Rotate` change les dimensions du pixmap.
fuzz_target!(|data: &[u8]| {
    let Ok(doc) = pdf_core::Document::open(data.to_vec()) else {
        return;
    };
    let Ok(page_count) = doc.page_count() else {
        return;
    };
    for index in 0..page_count.min(2) {
        let Ok(page) = doc.page(index) else {
            continue;
        };
        let Ok(content) = doc.page_content(&page) else {
            continue;
        };
        let Ok(display) = Interpreter::run_page_with_annotations(&doc, &page, &content) else {
            continue;
        };
        let _ = pdf_render::render_page_rotated(&display, page.media_box, page.rotate, 1.0);
    }
});
