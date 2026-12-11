#![no_main]

use libfuzzer_sys::fuzz_target;
use pdf_core::interp::Interpreter;

// Audit 2026-10-26 #44 : `pdf-text` n'était couvert par aucune cible. Va
// jusqu'à l'extraction de texte positionné (`extract_page_text`) des
// premières pages, puis exerce les requêtes de la visionneuse (sélection
// par point, par mot, par ligne, plage, recherche) sur le résultat. Ces
// requêtes manipulent des index de caractères et des plages : c'est là
// qu'un découpage au milieu d'un caractère UTF-8 ou un index hors bornes
// ferait paniquer.
fuzz_target!(|data: &[u8]| {
    // La normalisation de recherche reçoit du texte saisi par l'utilisateur
    // comme du texte extrait : on la nourrit aussi des octets bruts.
    let _ = pdf_text::normalize_for_search(&String::from_utf8_lossy(data));

    let Ok(doc) = pdf_core::Document::open(data.to_vec()) else {
        return;
    };
    let Ok(page_count) = doc.page_count() else {
        return;
    };
    for index in 0..page_count.min(3) {
        let Ok(page) = doc.page(index) else {
            continue;
        };
        let Ok(content) = doc.page_content(&page) else {
            continue;
        };
        let Ok(display) = Interpreter::run_page_with_annotations(&doc, &page, &content) else {
            continue;
        };
        let _ = pdf_text::extract_text(&display);
        let text = pdf_text::extract_page_text(&display);
        exercise_queries(&text, page.media_box);
    }
});

fn exercise_queries(text: &pdf_text::PageText, media_box: [f64; 4]) {
    let count = text.char_count();
    // Bornes incluses à dessein : `count` et `count + 1` sont hors plage.
    let probes = [0, 1, count / 2, count.saturating_sub(1), count, count + 1];
    for &index in &probes {
        let _ = text.word_range_at(index);
        let _ = text.line_range_at(index);
    }
    for &start in &probes {
        for &end in &probes {
            let _ = text.text_in_range(start..end);
            let _ = text.rects_in_range(start..end);
        }
    }

    let [x0, y0, x1, y1] = media_box;
    for point in [
        (x0, y0),
        ((x0 + x1) / 2.0, (y0 + y1) / 2.0),
        (x1, y1),
        (f64::NAN, 0.0),
    ] {
        let _ = text.char_index_at(point);
    }

    // Requête tirée du texte lui-même (trouve au moins une occurrence) et
    // requêtes limites (vide, espace, caractère combinant).
    let own: String = text.text().chars().take(4).collect();
    for query in [own.as_str(), "", " ", "e\u{301}", "ﬁ"] {
        let _ = text.find_matches(query);
    }
}
