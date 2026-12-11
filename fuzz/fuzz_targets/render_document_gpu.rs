#![no_main]

use libfuzzer_sys::fuzz_target;
use pdf_core::interp::Interpreter;
use pdf_render_gpu::GpuRenderer;

// Audit 2026-10-26 #44 : les panics propres au back-end GPU (texture au-delà
// des limites du device, #10 ; NaN/inf jusqu'au tessellateur, #14)
// échappaient à `render_document`, qui ne rend qu'en CPU. Même parcours que
// `render_document`, avec `pdf-render-gpu`.
//
// Derrière la feature `gpu` et hors CI : les runners GitHub Actions n'ont
// pas d'adaptateur `wgpu` utilisable, la cible n'y ferait rien. À lancer à
// la main sur un Mac (voir fuzz/README.md).

thread_local! {
    // Négocier un device coûte des centaines de millisecondes : une seule
    // fois par processus, pas à chaque entrée.
    static RENDERER: Option<GpuRenderer> = {
        let renderer = GpuRenderer::new();
        if renderer.is_none() {
            eprintln!("render_document_gpu: aucun adaptateur wgpu, cette cible ne teste rien");
        }
        renderer
    };
}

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
        RENDERER.with(|renderer| {
            if let Some(renderer) = renderer {
                let _ = renderer.render_page_rotated(&display, page.media_box, page.rotate, 1.0);
            }
        });
    }
});
