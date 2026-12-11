//! Comparaison pixel automatisée entre `pdf-render` (CPU, `tiny-skia`) et
//! `pdf-render-gpu` (`wgpu`) sur le corpus de fixtures réels — comble le
//! trou signalé dans sprint.md (Sprint 9-10) : jusqu'ici la parité entre les
//! deux back-ends n'était vérifiée que par quelques assertions de pixels
//! ciblées (voir `src/lib.rs::tests`), pas par un vrai diff page entière.
//!
//! Les deux rasteriseurs ont des pipelines différents (rastérisation
//! logicielle vs tessellation `lyon` + stencil GPU) : un écart d'anti-
//! aliasing de quelques niveaux par canal sur les bords est attendu et
//! toléré, mais un écart massif (mauvaise position, couleur, page vide)
//! ne l'est pas.
//!
//! Si aucun adaptateur `wgpu` n'est disponible dans l'environnement (CI sans
//! GPU/Metal), les tests s'auto-neutralisent (`eprintln!` + retour anticipé)
//! plutôt que d'échouer, comme le reste de la suite `pdf-render-gpu`.

use pdf_core::display::DisplayList;
use pdf_core::interp::Interpreter;
use pdf_core::Document;
use pdf_render_gpu::GpuRenderer;

fn build_display(pdf_bytes: &[u8]) -> (DisplayList, [f64; 4], i32) {
    let doc = Document::open(pdf_bytes.to_vec()).expect("document should open");
    let page = doc.page(0).expect("page 0 should exist");
    let content = doc.page_content(&page).expect("page content should decode");
    let display = Interpreter::run_page(&doc, page.resources.clone(), &content)
        .expect("content stream should interpret");
    (display, page.media_box, page.rotate)
}

/// Fraction de pixels dont au moins un canal diffère de plus de
/// `channel_tolerance` entre les deux images (mêmes dimensions requises).
fn differing_ratio(cpu: &[u8], gpu: &[u8], channel_tolerance: u8) -> f64 {
    assert_eq!(
        cpu.len(),
        gpu.len(),
        "buffer size mismatch between backends"
    );
    let total_pixels = cpu.len() / 4;
    let mut differing = 0usize;
    for px in 0..total_pixels {
        let o = px * 4;
        let pixel_differs = (0..4).any(|c| cpu[o + c].abs_diff(gpu[o + c]) > channel_tolerance);
        if pixel_differs {
            differing += 1;
        }
    }
    differing as f64 / total_pixels as f64
}

/// Rend la première page de `pdf_bytes` sur les deux moteurs et vérifie que
/// la part de pixels différents reste sous `max_differing_ratio`.
fn assert_backends_agree(name: &str, pdf_bytes: &[u8], max_differing_ratio: f64) {
    let Some(renderer) = GpuRenderer::new() else {
        eprintln!("no wgpu adapter available in this environment, skipping");
        return;
    };

    let (display, media_box, rotate) = build_display(pdf_bytes);

    let cpu = pdf_render::render_page_rotated(&display, media_box, rotate, 1.0)
        .expect("CPU render should succeed");
    let gpu = renderer
        .render_page_rotated(&display, media_box, rotate, 1.0)
        .expect("GPU render should succeed");

    assert_eq!(
        (cpu.width(), cpu.height()),
        (gpu.width, gpu.height),
        "CPU and GPU backends disagree on output dimensions for '{name}'"
    );

    let ratio = differing_ratio(cpu.data(), &gpu.rgba, 24);
    assert!(
        ratio <= max_differing_ratio,
        "CPU/GPU pixel mismatch for '{name}': {:.3}% of pixels differ (limit {:.3}%)",
        ratio * 100.0,
        max_differing_ratio * 100.0
    );
}

macro_rules! cross_backend_test {
    ($test_name:ident, $fixture:expr, $max_differing_ratio:expr) => {
        #[test]
        fn $test_name() {
            let bytes = include_bytes!(concat!("../../pdf-core/tests/fixtures/", $fixture));
            assert_backends_agree($fixture, bytes, $max_differing_ratio);
        }
    };
}

/// PDF minimal généré (pas de fixture binaire) : une page `width`×`height`
/// au flux `content`, avec `/F1` = Helvetica (contour via la substitution
/// système macOS, voir `pdf-core::font`).
fn pdf_with_content(width: u32, height: u32, content: &str) -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] \
             /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 \
             /BaseFont /Helvetica /Encoding /WinAnsiEncoding >> >> >> \
             /Contents 4 0 R >>"
        ),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    let mut bytes = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref_offset = bytes.len();
    let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1);
    for off in &offsets {
        xref.push_str(&format!("{off:010} 00000 n \n"));
    }
    xref.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF",
        offsets.len() + 1
    ));
    bytes.extend_from_slice(xref.as_bytes());
    bytes
}

/// Modes `Tr` sur un texte de 60 pt : remplissage rouge, contour bleu.
fn text_mode_pdf(mode: u8) -> Vec<u8> {
    pdf_with_content(
        300,
        120,
        &format!("BT /F1 60 Tf 1 0 0 rg 0 0 1 RG 2 w {mode} Tr 10 40 Td (Hag) Tj ET"),
    )
}

macro_rules! cross_backend_text_mode_test {
    ($test_name:ident, $mode:expr) => {
        #[test]
        fn $test_name() {
            assert_backends_agree(stringify!($test_name), &text_mode_pdf($mode), 0.02);
        }
    };
}

// Seuils un peu plus larges que les images filles/texte (bords anti-aliasés
// plus nombreux, densité de traits plus élevée).
cross_backend_test!(cross_backend_minimal, "minimal.pdf", 0.01);
cross_backend_test!(
    cross_backend_multipage_classic_xref,
    "multipage_classic_xref.pdf",
    0.02
);
cross_backend_test!(
    cross_backend_embedded_truetype_font,
    "embedded_truetype_font.pdf",
    0.02
);
cross_backend_test!(
    cross_backend_embedded_cff_font,
    "embedded_cff_font.pdf",
    0.02
);
cross_backend_test!(cross_backend_rotated_page, "rotated_page.pdf", 0.02);
cross_backend_test!(cross_backend_image_jpeg, "image_jpeg.pdf", 0.03);
cross_backend_test!(cross_backend_image_smask, "image_smask.pdf", 0.03);
cross_backend_test!(
    cross_backend_type0_cid_truetype,
    "type0_cid_truetype.pdf",
    0.02
);
cross_backend_test!(cross_backend_type0_cid_cff, "type0_cid_cff.pdf", 0.02);
cross_backend_test!(
    cross_backend_bold_italic_standard_fonts,
    "bold_italic_standard_fonts.pdf",
    0.02
);
cross_backend_test!(cross_backend_cmyk_jpeg, "cmyk_jpeg.pdf", 0.03);
cross_backend_test!(
    cross_backend_scanned_page_like,
    "scanned_page_like.pdf",
    0.03
);

cross_backend_text_mode_test!(cross_backend_text_mode_0_fill, 0);
cross_backend_text_mode_test!(cross_backend_text_mode_1_stroke, 1);
cross_backend_text_mode_test!(cross_backend_text_mode_2_fill_stroke, 2);
cross_backend_text_mode_test!(cross_backend_text_mode_3_invisible, 3);

/// `Tr 7` : le texte ne peint rien mais rogne le rectangle vert qui suit,
/// jusqu'au `Q` (stencil côté GPU, masque côté CPU).
#[test]
fn cross_backend_text_mode_7_clip() {
    let pdf = pdf_with_content(
        300,
        120,
        "q BT /F1 60 Tf 7 Tr 10 40 Td (Hag) Tj ET 0 1 0 rg 0 0 300 120 re f Q \
         0 0 1 rg 0 0 20 20 re f",
    );
    assert_backends_agree("text_mode_7_clip", &pdf, 0.02);
}

/// Pointillés avec phase, motif impair, rectangle (sous-chemin fermé),
/// courbe, CTM mise à l'échelle, et motifs invalides (trait plein).
#[test]
fn cross_backend_dash_patterns() {
    let pdf = pdf_with_content(
        200,
        200,
        "2 w 10 190 m 190 190 l S \
         [12 6] 3 d 10 175 m 190 175 l S \
         [8] 0 d 10 160 m 190 160 l S \
         [10 4 2 4] 0 d 0 0 1 RG 20 20 70 120 re S \
         [6 3] 0 d 1 0 0 RG 3 w 110 40 m 110 140 190 140 190 40 c S \
         q 2 0 0 2 0 0 cm [3 2] 0 d 0.5 w 5 5 m 95 5 l S Q \
         0 G 2 w [0 0] 0 d 10 10 m 190 10 l S \
         [0.000000001 0.000000001] 0 d 10 16 m 190 16 l S",
    );
    assert_backends_agree("dash_patterns", &pdf, 0.02);
}

/// Sonde explicite de la phase côté GPU, mêmes points que le test CPU
/// `dash_pattern_with_phase_alternates_dashes_and_gaps` de `pdf-render` :
/// `[20 10] 5 d` de x = 10 à 190 donne des tirets sur [10,25], [35,55],
/// [65,85]… Le diff global tolère quelques pixels décalés ; ici, un
/// décalage de phase serait détecté.
#[test]
fn gpu_dash_phase_matches_the_cpu_probes() {
    let Some(renderer) = GpuRenderer::new() else {
        eprintln!("no wgpu adapter available in this environment, skipping");
        return;
    };
    let pdf = pdf_with_content(200, 100, "4 w [20 10] 5 d 10 50 m 190 50 l S");
    let (display, media_box, _) = build_display(&pdf);
    let page = renderer
        .render_page(&display, media_box)
        .expect("GPU render should succeed");
    let ink = |x: u32| {
        let o = ((50 * page.width + x) * 4) as usize;
        page.rgba[o..o + 3].iter().any(|c| *c < 245)
    };
    for x in [12, 20, 40, 50, 70, 80] {
        assert!(ink(x), "tiret attendu en x = {x}");
    }
    for x in [27, 33, 57, 63, 87, 93] {
        assert!(!ink(x), "espace attendu en x = {x}");
    }
}
