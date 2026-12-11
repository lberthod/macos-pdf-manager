//! Modes de rendu du texte (`Tr`, ISO 32000-1 §9.3.6) et pointillés (`d`,
//! §8.4.3.6) sur le moteur CPU, chacun à partir d'un PDF minimal généré ici
//! même (pas de fixture binaire) : vérifications de pixels ciblées, plus un
//! golden pour la page de pointillés.
//!
//! La police est Helvetica non intégrée : son contour vient de la
//! substitution système macOS (`pdf-core::font`). Sans contour (autre
//! plateforme), les tests de pixels de texte s'auto-neutralisent ; la CI
//! tourne sur macOS, donc ils y sont exercés.

mod support;

use pdf_core::display::{DisplayItem, DisplayList};
use pdf_core::interp::Interpreter;
use pdf_core::Document;
use tiny_skia::Pixmap;

/// PDF d'une page `width`×`height` dont le flux de contenu est `content`,
/// avec `/F1` = Helvetica (WinAnsi) dans les ressources.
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

fn display_of(pdf: &[u8]) -> (DisplayList, [f64; 4]) {
    let doc = Document::open(pdf.to_vec()).expect("document should open");
    let page = doc.page(0).expect("page 0 should exist");
    let content = doc.page_content(&page).expect("content should decode");
    let display = Interpreter::run_page(&doc, page.resources.clone(), &content)
        .expect("content should interpret");
    (display, page.media_box)
}

fn render(pdf: &[u8]) -> (DisplayList, Pixmap) {
    let (display, media_box) = display_of(pdf);
    let pixmap = pdf_render::render_page(&display, media_box).expect("render should succeed");
    (display, pixmap)
}

fn has_outlines(display: &DisplayList) -> bool {
    display.items.iter().any(|i| {
        matches!(
            i,
            DisplayItem::Glyph {
                outline: Some(_),
                ..
            }
        )
    })
}

/// Texte de la page tel que `pdf-text` le lit : l'Unicode de chaque glyphe,
/// dans l'ordre d'émission.
fn glyph_text(display: &DisplayList) -> String {
    display
        .items
        .iter()
        .filter_map(|i| match i {
            DisplayItem::Glyph { unicode, .. } => *unicode,
            _ => None,
        })
        .collect()
}

#[derive(Default, Debug)]
struct Census {
    red: usize,
    blue: usize,
    green: usize,
    other_ink: usize,
}

fn census(pixmap: &Pixmap) -> Census {
    let mut c = Census::default();
    for px in pixmap.pixels() {
        let (r, g, b) = (px.red(), px.green(), px.blue());
        if r > 245 && g > 245 && b > 245 {
            continue;
        }
        if r > 180 && g < 90 && b < 90 {
            c.red += 1;
        } else if b > 180 && r < 90 && g < 90 {
            c.blue += 1;
        } else if g > 150 && r < 90 && b < 90 {
            c.green += 1;
        } else {
            c.other_ink += 1;
        }
    }
    c
}

fn rgb_at(pixmap: &Pixmap, x: u32, y: u32) -> (u8, u8, u8) {
    let px = pixmap.pixel(x, y).unwrap();
    (px.red(), px.green(), px.blue())
}

const WHITE: (u8, u8, u8) = (255, 255, 255);

/// Un « H » de 150 pt : remplissage rouge, contour bleu de 3 pt, mode `mode`.
fn text_mode_pdf(mode: u8) -> Vec<u8> {
    pdf_with_content(
        160,
        180,
        &format!("BT /F1 150 Tf 1 0 0 rg 0 0 1 RG 3 w {mode} Tr 20 40 Td (H) Tj ET"),
    )
}

/// Seuil d'encre « significative » : le « H » de 150 pt couvre ~3500 px.
const MIN_INK: usize = 500;

#[test]
fn tr0_fills_without_stroking() {
    let (display, pixmap) = render(&text_mode_pdf(0));
    if !has_outlines(&display) {
        eprintln!("no Helvetica outline on this platform, skipping");
        return;
    }
    let c = census(&pixmap);
    assert!(c.red > MIN_INK, "{c:?}");
    assert_eq!(c.blue, 0, "{c:?}");
}

#[test]
fn tr1_strokes_without_filling() {
    let (display, pixmap) = render(&text_mode_pdf(1));
    if !has_outlines(&display) {
        eprintln!("no Helvetica outline on this platform, skipping");
        return;
    }
    let c = census(&pixmap);
    assert!(c.blue > MIN_INK, "{c:?}");
    assert_eq!(c.red, 0, "{c:?}");
}

#[test]
fn tr2_fills_then_strokes() {
    let (display, pixmap) = render(&text_mode_pdf(2));
    if !has_outlines(&display) {
        eprintln!("no Helvetica outline on this platform, skipping");
        return;
    }
    let c = census(&pixmap);
    assert!(c.red > MIN_INK, "{c:?}");
    assert!(c.blue > MIN_INK, "{c:?}");
    // Le contour est peint par-dessus le remplissage : le remplissage
    // seul (`Tr 0`) a plus de rouge.
    let (_, fill_only) = render(&text_mode_pdf(0));
    assert!(census(&fill_only).red > c.red);
}

/// Cas de la couche OCR d'un scan : le texte `Tr 3` ne laisse aucun pixel,
/// mais reste dans la display list avec son Unicode — exactement ce que lit
/// `pdf-text` (voir aussi `pdf-text`'s `invisible_text_is_still_extracted`).
#[test]
fn tr3_paints_nothing_but_stays_extractable() {
    let pdf = pdf_with_content(
        300,
        100,
        "0.5 g 0 0 60 100 re f \
         BT /F1 30 Tf 0 g 3 Tr 10 40 Td (Invisible OCR) Tj ET",
    );
    let (display, pixmap) = render(&pdf);
    assert_eq!(glyph_text(&display), "Invisible OCR");
    // Seul le rectangle gris de 60 px de large est peint : rien au-delà.
    for x in 61..300 {
        for y in 0..100 {
            assert_eq!(rgb_at(&pixmap, x, y), WHITE, "ink at ({x},{y})");
        }
    }
    assert_ne!(rgb_at(&pixmap, 30, 50), WHITE);
}

/// `Tr 7` : rien n'est peint pour le texte, mais le rectangle vert pleine
/// page qui suit (avant `Q`) ne passe que dans la forme du « H » ; après le
/// `Q`, le clip texte disparaît (carré bleu en bas à gauche peint).
#[test]
fn tr7_clips_following_content_to_the_glyphs_until_q() {
    let pdf = pdf_with_content(
        160,
        180,
        "q BT /F1 150 Tf 1 0 0 rg 7 Tr 20 40 Td (H) Tj ET \
         0 1 0 rg 0 0 160 180 re f Q \
         0 0 1 rg 0 0 10 10 re f",
    );
    let (display, pixmap) = render(&pdf);
    if !has_outlines(&display) {
        eprintln!("no Helvetica outline on this platform, skipping");
        return;
    }
    let c = census(&pixmap);
    let page = 160 * 180;
    assert_eq!(c.red, 0, "le texte Tr 7 ne doit pas être peint: {c:?}");
    assert!(
        c.green > page / 30 && c.green < page * 2 / 5,
        "le vert doit être limité à la forme du H: {c:?}"
    );
    // Coin haut-droit, hors du « H » : blanc malgré le rectangle plein page.
    assert_eq!(rgb_at(&pixmap, 155, 5), WHITE);
    // Carré bleu après `Q` (coin bas-gauche, y device = 180 - 5).
    assert_eq!(rgb_at(&pixmap, 5, 175), (0, 0, 255));
}

/// Un trait horizontal de 4 pt de y = 50, x = 10 → 190, motif `[20 10]`
/// avec une phase de 5 : tirets sur x ∈ [10,25], [35,55], [65,85]…
fn dash_line_pdf(dash: &str) -> Vec<u8> {
    pdf_with_content(200, 100, &format!("4 w {dash} 10 50 m 190 50 l S"))
}

#[test]
fn dash_pattern_with_phase_alternates_dashes_and_gaps() {
    let (_, pixmap) = render(&dash_line_pdf("[20 10] 5 d"));
    let y = 50; // device : 100 - 50.
    let ink = |x| rgb_at(&pixmap, x, y) != WHITE;
    for x in [12, 20, 40, 50, 70, 80] {
        assert!(ink(x), "tiret attendu en x = {x}");
    }
    for x in [27, 33, 57, 63, 87, 93] {
        assert!(!ink(x), "espace attendu en x = {x}");
    }
}

/// Tableau vide, nul, négatif, ou motif minuscule (qui produirait des
/// milliards de tirets) : trait plein, sans panique ni boucle.
#[test]
fn invalid_or_degenerate_dash_patterns_stroke_a_solid_line() {
    for dash in [
        "[] 0 d",
        "[0 0] 0 d",
        "[5 -2] 0 d",
        "[0.000000001 0.000000001] 0 d",
    ] {
        let (_, pixmap) = render(&dash_line_pdf(dash));
        for x in (12..188).step_by(4) {
            assert_ne!(rgb_at(&pixmap, x, 50), WHITE, "{dash}: trou en x = {x}");
        }
    }
}

/// Page de référence : traits pleins, pointillés avec phase, motif impair,
/// rectangle et courbe pointillés, CTM mise à l'échelle.
fn dash_showcase_pdf() -> Vec<u8> {
    pdf_with_content(
        200,
        200,
        "2 w 10 190 m 190 190 l S \
         [12 6] 3 d 10 175 m 190 175 l S \
         [8] 0 d 10 160 m 190 160 l S \
         [10 4 2 4] 0 d 0 0 1 RG 20 20 70 120 re S \
         [6 3] 0 d 1 0 0 RG 110 40 m 110 140 190 140 190 40 c S \
         q 2 0 0 2 0 0 cm [3 2] 0 d 0.5 w 5 5 m 95 5 l S Q",
    )
}

#[test]
fn golden_dash_showcase() {
    let pixmap = support::render_first_page(&dash_showcase_pdf());
    support::assert_matches_golden("golden_dash_showcase", &pixmap);
}
