//! Table de références croisées : format classique et cross-reference
//! streams (PDF 1.5+), plus reconstruction de secours — architecture.md §4.2.

use crate::error::{PdfError, Result};
use crate::filters::decode_stream;
use crate::lexer::{Lexer, Token};
use crate::object::{Dictionary, Object};
use crate::parser::Parser;
use std::collections::BTreeMap;

/// Emplacement d'un objet indirect : soit un offset direct dans le fichier,
/// soit un objet compressé dans un object stream (`/Type /ObjStm`, PDF 1.5+).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XrefEntry {
    Offset(usize),
    Compressed { stream_num: u32, index: u32 },
}

/// Table num d'objet -> emplacement.
#[derive(Debug, Clone, Default)]
pub struct XrefTable {
    pub entries: BTreeMap<u32, XrefEntry>,
}

/// Forme de la section xref la plus récente d'un document (celle visée par
/// `startxref`, avant de suivre `/Prev`) — `pub(crate)` : sert à
/// `Document::save_incremental` (AUDIT_FIXES_2026-09-03.md #14) pour décider
/// s'il faut chaîner une nouvelle section classique ou un nouveau flux xref
/// (`/Type /XRef`). ISO 32000-1 §7.5.8 attend un flux xref pour toute mise à
/// jour d'un document qui en utilise déjà un : une section classique
/// chaînée par `/Prev` vers un flux xref est certes tolérée en lecture par
/// la plupart des lecteurs (dont le nôtre), mais pas garantie par la spec,
/// et refusée ou "réparée" par des lecteurs stricts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum XrefKind {
    Classic,
    Stream,
}

/// Cherche `startxref` en partant de la fin du fichier et lit l'offset qui
/// suit. `pub(crate)` : réutilisé par `document::save_incremental` (Sprint
/// 13-14) pour retrouver l'offset auquel chaîner via `/Prev` la nouvelle
/// section xref ajoutée en fin de fichier.
pub(crate) fn find_startxref_offset(data: &[u8]) -> Result<usize> {
    const NEEDLE: &[u8] = b"startxref";
    let tail_start = data.len().saturating_sub(2048);
    let search_zone = &data[tail_start..];
    let rel = search_zone
        .windows(NEEDLE.len())
        .rposition(|w| w == NEEDLE)
        .ok_or_else(|| PdfError::InvalidXref("`startxref` keyword not found".into()))?;
    let abs = tail_start + rel + NEEDLE.len();
    let mut lexer = Lexer::with_pos(data, abs);
    match lexer.next_token()? {
        Some(Token::Integer(n)) if n >= 0 => to_offset(n, "`startxref` offset"),
        other => Err(PdfError::InvalidXref(format!(
            "expected offset after `startxref`, found {other:?}"
        ))),
    }
}

/// Parse la table xref (classique ou stream) à l'offset donné, en suivant
/// les chaînes `/Prev` (et `/XRefStm` pour les mises à jour hybrides) pour
/// les mises à jour incrémentales.
pub(crate) fn parse_xref_chain(data: &[u8]) -> Result<(XrefTable, Dictionary, XrefKind)> {
    let Ok(start_offset) = find_startxref_offset(data) else {
        return reconstruct_by_scan(data).map(|(t, d)| (t, d, XrefKind::Classic));
    };
    let kind = match Lexer::with_pos(data, start_offset).next_token() {
        Ok(Some(Token::Keyword(kw))) if kw == "xref" => XrefKind::Classic,
        _ => XrefKind::Stream,
    };
    let mut table = XrefTable::default();
    let mut trailer = Dictionary::new();
    let mut next_offset = Some(start_offset);
    let mut visited = std::collections::HashSet::new();

    while let Some(offset) = next_offset {
        if !visited.insert(offset) {
            break; // évite les boucles /Prev malformées
        }

        match parse_xref_section(data, offset) {
            Ok((section_table, section_trailer)) => {
                // Les entrées les plus récentes (première section lue) priment.
                for (num, entry) in section_table.entries {
                    table.entries.entry(num).or_insert(entry);
                }
                for (key, value) in section_trailer.iter() {
                    trailer
                        .0
                        .entry(key.clone())
                        .or_insert_with(|| value.clone());
                }
                next_offset = section_trailer
                    .get("Prev")
                    .and_then(|o| o.as_int())
                    // Un /Prev négatif ou hors de `usize` termine la chaîne.
                    .and_then(|n| usize::try_from(n).ok());
            }
            Err(_) => break,
        }
    }

    if table.entries.is_empty() {
        return reconstruct_by_scan(data).map(|(t, d)| (t, d, XrefKind::Classic));
    }

    Ok((table, trailer, kind))
}

/// Distingue une section xref classique (`xref` ... `trailer`) d'un
/// cross-reference stream (objet indirect dont le dict a `/Type /XRef`).
fn parse_xref_section(data: &[u8], offset: usize) -> Result<(XrefTable, Dictionary)> {
    let mut probe = Lexer::with_pos(data, offset);
    match probe.next_token()? {
        Some(Token::Keyword(kw)) if kw == "xref" => parse_classic_xref_section(data, offset),
        _ => parse_xref_stream_section(data, offset),
    }
}

fn parse_classic_xref_section(data: &[u8], offset: usize) -> Result<(XrefTable, Dictionary)> {
    let mut lexer = Lexer::with_pos(data, offset);
    match lexer.next_token()? {
        Some(Token::Keyword(kw)) if kw == "xref" => {}
        other => {
            return Err(PdfError::InvalidXref(format!(
                "expected `xref` keyword at offset {offset}, found {other:?}"
            )))
        }
    }

    let mut table = XrefTable::default();
    loop {
        let checkpoint = lexer.pos();
        match lexer.next_token()? {
            Some(Token::Integer(start)) => {
                let Some(Token::Integer(count)) = lexer.next_token()? else {
                    return Err(PdfError::InvalidXref(
                        "malformed xref subsection header".into(),
                    ));
                };
                for i in 0..count {
                    let Some(Token::Integer(off)) = lexer.next_token()? else {
                        return Err(PdfError::InvalidXref("malformed xref entry".into()));
                    };
                    let Some(Token::Integer(_gen)) = lexer.next_token()? else {
                        return Err(PdfError::InvalidXref("malformed xref entry".into()));
                    };
                    let Some(Token::Keyword(kind)) = lexer.next_token()? else {
                        return Err(PdfError::InvalidXref("malformed xref entry".into()));
                    };
                    if kind == "n" {
                        table.entries.insert(
                            subsection_object_num(start, i)?,
                            XrefEntry::Offset(to_offset(off, "xref entry offset")?),
                        );
                    }
                }
            }
            _ => {
                lexer.seek(checkpoint);
                break;
            }
        }
    }

    match lexer.next_token()? {
        Some(Token::Keyword(kw)) if kw == "trailer" => {}
        other => {
            return Err(PdfError::InvalidXref(format!(
                "expected `trailer` keyword, found {other:?}"
            )))
        }
    }

    let mut parser = Parser::with_pos(data, lexer.pos());
    let trailer_obj = parser.parse_object()?;
    let trailer = trailer_obj
        .as_dict()
        .cloned()
        .ok_or_else(|| PdfError::InvalidXref("trailer is not a dictionary".into()))?;

    Ok((table, trailer))
}

/// Parse un cross-reference stream (PDF 1.5+, ISO 32000-1 §7.5.8) : un objet
/// indirect `/Type /XRef` dont le flux (souvent `FlateDecode` + prédicteur
/// PNG) contient des enregistrements de largeur fixe décrits par `/W`.
fn parse_xref_stream_section(data: &[u8], offset: usize) -> Result<(XrefTable, Dictionary)> {
    let mut parser = Parser::with_pos(data, offset);
    let (_num, _gen, object) = parser.parse_indirect_object()?;
    let Object::Stream(stream) = object else {
        return Err(PdfError::InvalidXref(
            "expected a stream object for cross-reference stream".into(),
        ));
    };

    let dict = stream.dict.clone();
    match dict.get("Type").and_then(|o| o.as_name()) {
        Some("XRef") => {}
        other => {
            return Err(PdfError::InvalidXref(format!(
                "expected /Type /XRef, found {other:?}"
            )))
        }
    }

    let widths: Vec<usize> = dict
        .get("W")
        .and_then(|o| o.as_array())
        .ok_or_else(|| PdfError::MissingKey("W".into()))?
        .iter()
        .map(|o| match o.as_int() {
            // Une largeur négative est invalide (ISO 32000-1 §7.5.8.2, /W ne
            // contient que des entiers >= 0) ; un cast direct en `usize`
            // s'enroulerait vers une valeur énorme et ferait déborder
            // `record_len` plus bas (panique en build debug/fuzz).
            Some(n) if n >= 0 => to_offset(n, "/W entry"),
            _ => Err(PdfError::InvalidXref(
                "/W entries must be non-negative integers".into(),
            )),
        })
        .collect::<Result<_>>()?;
    if widths.len() != 3 {
        return Err(PdfError::InvalidXref(
            "/W must have exactly 3 entries".into(),
        ));
    }
    let (w0, w1, w2) = (widths[0], widths[1], widths[2]);
    let record_len = w0
        .checked_add(w1)
        .and_then(|sum| sum.checked_add(w2))
        .ok_or_else(|| PdfError::InvalidXref("/W entries overflow".into()))?;

    let size = dict.get_int("Size").unwrap_or(0);
    let index: Vec<i64> = match dict.get("Index").and_then(|o| o.as_array()) {
        Some(items) => items.iter().filter_map(|o| o.as_int()).collect(),
        None => vec![0, size],
    };

    let decoded = decode_stream(&stream)?;
    if record_len == 0 {
        return Err(PdfError::InvalidXref("/W entries sum to zero".into()));
    }

    let mut table = XrefTable::default();
    let mut cursor = 0usize;
    for pair in index.chunks(2) {
        let [start, count] = [pair[0], *pair.get(1).unwrap_or(&0)];
        for i in 0..count {
            if cursor + record_len > decoded.len() {
                break;
            }
            let record = &decoded[cursor..cursor + record_len];
            cursor += record_len;

            let field_type = if w0 == 0 {
                1 // Par défaut (absence de /W[0]) : entrée "en usage" classique.
            } else {
                be_bytes_to_u64(&record[0..w0])
            };
            let field2 = be_bytes_to_u64(&record[w0..w0 + w1]);
            let field3 = be_bytes_to_u64(&record[w0 + w1..w0 + w1 + w2]);

            match field_type {
                0 => {} // objet libre : ignoré.
                1 => {
                    table.entries.insert(
                        subsection_object_num(start, i)?,
                        XrefEntry::Offset(to_offset(field2, "xref stream offset")?),
                    );
                }
                2 => {
                    table.entries.insert(
                        subsection_object_num(start, i)?,
                        XrefEntry::Compressed {
                            stream_num: to_u32(field2, "object stream number")?,
                            index: to_u32(field3, "object stream index")?,
                        },
                    );
                }
                _ => {} // types réservés futurs : ignorés.
            }
        }
    }

    Ok((table, dict))
}

/// Numéro de la `i`-ième entrée d'une sous-section xref qui commence à
/// l'objet `start` (classique : `start count` ; flux : paire de `/Index`).
/// Les deux valeurs viennent du fichier : un `start + i` nu déborde `i64`
/// (panique en build debug/fuzz) avec un `start` proche de `i64::MAX`, et
/// le cast `as u32` replie un numéro négatif ou supérieur à `u32::MAX` sur
/// un autre objet — une xref forgée pourrait ainsi rediriger l'objet 0 ou
/// le catalogue. Un numéro hors de `0..=u32::MAX` rend la section invalide :
/// l'appelant passe alors à la section suivante ou à la reconstruction.
fn subsection_object_num(start: i64, i: i64) -> Result<u32> {
    start
        .checked_add(i)
        .and_then(|num| u32::try_from(num).ok())
        .ok_or_else(|| {
            PdfError::InvalidXref(format!(
                "object number out of range in the xref subsection starting at {start}"
            ))
        })
}

/// Convertit en `usize` un offset (ou une largeur `/W`) lu dans le fichier.
/// Un cast `as usize` transformait un offset négatif en offset énorme, et
/// tronquerait sur une cible 32 bits une valeur au-delà de 4 Gio : on rejette
/// la section à la place, comme pour toute entrée mal formée.
fn to_offset<T>(value: T, what: &str) -> Result<usize>
where
    T: Copy + std::fmt::Display,
    usize: TryFrom<T>,
{
    usize::try_from(value)
        .map_err(|_| PdfError::InvalidXref(format!("{what} out of range: {value}")))
}

/// Convertit en `u32` un numéro lu dans un flux xref (type 2 : numéro de
/// l'object stream et rang de l'objet dedans). Avec un champ `/W` de plus de
/// 4 octets, un cast `as u32` gardait les 32 bits de poids faible et
/// désignait donc un autre object stream ou un autre objet.
fn to_u32(value: u64, what: &str) -> Result<u32> {
    u32::try_from(value).map_err(|_| PdfError::InvalidXref(format!("{what} out of range: {value}")))
}

fn be_bytes_to_u64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0u64, |acc, &b| (acc << 8) | b as u64)
}

/// Reconstruction de secours : scanne le fichier **au niveau des octets**
/// (pas via le lexer) à la recherche du motif littéral `obj` précédé de
/// `N G `, pour reconstituer une table d'offsets. Un scan basé sur le lexer
/// échouerait dès qu'un flux compressé contient un octet ressemblant à un
/// délimiteur PDF ; les données brutes de `stream`/`endstream` sont
/// arbitraires et ne suivent pas la syntaxe des objets.
fn reconstruct_by_scan(data: &[u8]) -> Result<(XrefTable, Dictionary)> {
    let mut table = XrefTable::default();
    let mut search_from = 0usize;

    while let Some(rel) = find_subslice(&data[search_from..], b"obj") {
        let obj_pos = search_from + rel;
        search_from = obj_pos + 3;

        // Exclut `endobj` (qui contient `obj` comme sous-chaîne) et exige
        // que `obj` soit suivi d'un caractère non-régulier (espace/délimiteur).
        if obj_pos >= 3 && &data[obj_pos - 3..obj_pos] == b"end" {
            continue;
        }
        if data.get(obj_pos + 3).is_some_and(|&b| is_regular_byte(b)) {
            continue;
        }

        if let Some((num, start_pos)) = parse_header_backwards(data, obj_pos) {
            table.entries.insert(num, XrefEntry::Offset(start_pos));
        }
    }

    if table.entries.is_empty() {
        return Err(PdfError::InvalidXref(
            "no indirect objects found while reconstructing xref".into(),
        ));
    }

    // Cherche le dernier trailer explicite dans le fichier.
    if let Some(trailer_pos) = find_last_trailer(data) {
        let mut parser = Parser::with_pos(data, trailer_pos);
        if let Ok(obj) = parser.parse_object() {
            if let Some(dict) = obj.as_dict() {
                if dict.get("Root").is_some() {
                    return Ok((table, dict.clone()));
                }
            }
        }
    }

    // Dernier recours (pas de trailer exploitable) : cherche un objet
    // `/Type /Catalog` parmi les objets retrouvés et synthétise un trailer.
    if let Some(root_num) = find_catalog_object(data, &table) {
        let mut trailer = Dictionary::new();
        trailer.insert(
            "Root",
            Object::Reference(crate::object::ObjRef::new(root_num, 0)),
        );
        return Ok((table, trailer));
    }

    Ok((table, Dictionary::new()))
}

fn find_catalog_object(data: &[u8], table: &XrefTable) -> Option<u32> {
    for (&num, entry) in &table.entries {
        let XrefEntry::Offset(offset) = entry else {
            continue;
        };
        let mut parser = Parser::with_pos(data, *offset);
        let Ok((_, _, object)) = parser.parse_indirect_object() else {
            continue;
        };
        if let Some(dict) = object.as_dict() {
            if dict.get("Type").and_then(|o| o.as_name()) == Some("Catalog") {
                return Some(num);
            }
        }
    }
    None
}

fn find_last_trailer(data: &[u8]) -> Option<usize> {
    const NEEDLE: &[u8] = b"trailer";
    let rel = data.windows(NEEDLE.len()).rposition(|w| w == NEEDLE)?;
    Some(rel + NEEDLE.len())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn is_regular_byte(b: u8) -> bool {
    !matches!(
        b,
        b'\0'
            | b'\t'
            | b'\n'
            | 0x0C
            | b'\r'
            | b' '
            | b'('
            | b')'
            | b'<'
            | b'>'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'/'
            | b'%'
    )
}

/// Depuis la position du mot-clé `obj`, remonte dans le fichier pour lire
/// `N G ` (numéro d'objet, génération) au format brut, sans passer par le
/// lexer. Retourne `(numéro d'objet, offset de début de "N")`.
fn parse_header_backwards(data: &[u8], obj_pos: usize) -> Option<(u32, usize)> {
    let mut i = obj_pos;

    let skip_whitespace_backwards = |data: &[u8], mut i: usize| -> usize {
        while i > 0 && data[i - 1].is_ascii_whitespace() {
            i -= 1;
        }
        i
    };
    let read_digits_backwards = |data: &[u8], mut i: usize| -> (usize, usize) {
        let end = i;
        while i > 0 && data[i - 1].is_ascii_digit() {
            i -= 1;
        }
        (i, end)
    };

    i = skip_whitespace_backwards(data, i);
    let (gen_start, gen_end) = read_digits_backwards(data, i);
    if gen_start == gen_end {
        return None; // pas de génération numérique trouvée.
    }

    i = skip_whitespace_backwards(data, gen_start);
    let (num_start, num_end) = read_digits_backwards(data, i);
    if num_start == num_end {
        return None;
    }

    let num_str = std::str::from_utf8(&data[num_start..num_end]).ok()?;
    let num: u32 = num_str.parse().ok()?;
    Some((num, num_start))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `AUDIT_FIXES.md` #2 : une largeur `/W` négative s'enroulait autrefois
    /// en un `usize` énorme lors du cast, faisant déborder `record_len`
    /// (panique en build debug/fuzz). Vérifie que c'est maintenant rejeté
    /// proprement avec une erreur, sans jamais paniquer.
    #[test]
    fn negative_w_entry_is_rejected_instead_of_overflowing() {
        let body = "1 0 obj\n<< /Type /XRef /W [1 -1 1] /Size 1 /Index [0 1] /Length 0 >>\nstream\n\nendstream\nendobj\n";
        let data = body.as_bytes();
        let err = parse_xref_stream_section(data, 0).unwrap_err();
        assert!(matches!(err, PdfError::InvalidXref(_)));
    }

    /// Largeurs valides mais qui, additionnées via un `+` nu, auraient pu
    /// déborder `usize` sur une plateforme 32 bits ou avec des valeurs
    /// extrêmes ; vérifie que le `checked_add` renvoie une erreur propre
    /// plutôt que de paniquer (debug) ou de s'enrouler silencieusement
    /// (release).
    #[test]
    fn overflowing_w_sum_is_rejected_instead_of_wrapping() {
        let body = format!(
            "1 0 obj\n<< /Type /XRef /W [{max} {max} {max}] /Size 1 /Index [0 1] /Length 0 >>\nstream\n\nendstream\nendobj\n",
            max = i64::MAX
        );
        let data = body.as_bytes();
        let err = parse_xref_stream_section(data, 0).unwrap_err();
        assert!(matches!(err, PdfError::InvalidXref(_)));
    }

    fn classic_section(start: i64) -> String {
        format!(
            "xref\n{start} 2\n0000000010 00000 n \n0000000020 00000 n \ntrailer\n<< /Size 2 >>\n"
        )
    }

    /// Flux xref non compressé (`/ASCIIHexDecode` pour rester lisible) de
    /// deux entrées « en usage » aux offsets 10 et 20, numérotées depuis
    /// `start` via `/Index`.
    fn stream_section(start: i64) -> String {
        format!(
            "1 0 obj\n<< /Type /XRef /W [1 1 0] /Size 2 /Index [{start} 2] /Filter /ASCIIHexDecode /Length 9 >>\nstream\n010A0114>\nendstream\nendobj\n"
        )
    }

    /// Une sous-section qui finit pile sur `u32::MAX` reste valide.
    #[test]
    fn xref_subsection_may_end_on_u32_max() {
        let start = i64::from(u32::MAX) - 1;
        for (table, _) in [
            parse_classic_xref_section(classic_section(start).as_bytes(), 0).unwrap(),
            parse_xref_stream_section(stream_section(start).as_bytes(), 0).unwrap(),
        ] {
            let entries: Vec<_> = table.entries.into_iter().collect();
            assert_eq!(
                entries,
                [
                    (u32::MAX - 1, XrefEntry::Offset(10)),
                    (u32::MAX, XrefEntry::Offset(20)),
                ]
            );
        }
    }

    /// Un `start + i` hors de `0..=u32::MAX` ne doit ni paniquer (débordement
    /// `i64`), ni être replié par `as u32` sur un autre objet : avec
    /// `start = u32::MAX`, la 2e entrée devenait l'objet 0 ; avec
    /// `start = -1`, la 1re devenait l'objet `u32::MAX`.
    #[test]
    fn classic_xref_rejects_object_numbers_out_of_range() {
        for start in [i64::from(u32::MAX), -1, i64::MAX] {
            let err = parse_classic_xref_section(classic_section(start).as_bytes(), 0)
                .expect_err(&format!("start {start} must be rejected"));
            assert!(matches!(err, PdfError::InvalidXref(_)), "{err:?}");
        }
    }

    /// Un offset négatif dans une table classique devenait, par `as usize`,
    /// un offset énorme enregistré comme valide.
    #[test]
    fn classic_xref_rejects_a_negative_offset() {
        let data = b"xref\n0 1\n-0000000005 00000 n \ntrailer\n<< /Size 1 >>\n";
        let err = parse_classic_xref_section(data, 0).unwrap_err();
        assert!(matches!(err, PdfError::InvalidXref(_)), "{err:?}");
    }

    /// Flux xref d'une seule entrée de type 2, avec des champs de 5 octets.
    fn compressed_entry_section(stream_num_hex: &str, index_hex: &str) -> String {
        let hex = format!("02{stream_num_hex}{index_hex}>");
        format!(
            "1 0 obj\n<< /Type /XRef /W [1 5 5] /Size 1 /Index [7 1] /Filter /ASCIIHexDecode /Length {} >>\nstream\n{hex}\nendstream\nendobj\n",
            hex.len()
        )
    }

    /// Un numéro d'object stream ou un rang au-delà de `u32::MAX` était
    /// tronqué par `as u32` : `0x0100000005` devenait 5, un autre objet.
    #[test]
    fn xref_stream_rejects_compressed_entries_beyond_u32() {
        let ok = compressed_entry_section("0000000005", "00FFFFFFFF");
        let (table, _) = parse_xref_stream_section(ok.as_bytes(), 0).unwrap();
        assert_eq!(
            table.entries.get(&7),
            Some(&XrefEntry::Compressed {
                stream_num: 5,
                index: u32::MAX
            })
        );

        for (stream_num, index) in [("0100000005", "0000000000"), ("0000000005", "0100000000")] {
            let data = compressed_entry_section(stream_num, index);
            let err = parse_xref_stream_section(data.as_bytes(), 0)
                .expect_err(&format!("{stream_num}/{index} must be rejected"));
            assert!(matches!(err, PdfError::InvalidXref(_)), "{err:?}");
        }
    }

    /// Même contrôle pour les paires `/Index` d'un flux xref.
    #[test]
    fn xref_stream_rejects_object_numbers_out_of_range() {
        for start in [i64::from(u32::MAX), -1, i64::MAX] {
            let err = parse_xref_stream_section(stream_section(start).as_bytes(), 0)
                .expect_err(&format!("start {start} must be rejected"));
            assert!(matches!(err, PdfError::InvalidXref(_)), "{err:?}");
        }
    }
}
