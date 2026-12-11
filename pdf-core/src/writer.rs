//! Sérialisation d'`Object` en syntaxe PDF — architecture.md §4.2, symétrique
//! du lexer/parser (Sprint 1-4). Nécessaire à partir du Sprint 13-14 pour la
//! sauvegarde incrémentale (`document::save_incremental`) et la génération
//! de flux d'apparence (annotations, champs de formulaire).
//!
//! Partis pris pour rester simple et toujours correct plutôt que compact :
//! - Les chaînes (`Object::String`) sont toujours écrites en **chaîne
//!   hexadécimale** (`<...>`) plutôt qu'en littéral échappé — évite toute
//!   logique d'échappement de parenthèses/antislash, valide pour n'importe
//!   quelle séquence d'octets (texte, UTF-16BE avec BOM, binaire).
//! - Les noms (`Object::Name`) échappent en `#XX` tout octet en dehors de
//!   l'ASCII imprimable sans délimiteur PDF (ISO 32000-1 §7.3.5) plutôt que
//!   de supposer que le nom est déjà "propre".
//! - Les flux nouvellement créés par ce moteur (annotations, apparences) ne
//!   portent jamais de `/Filter` : les données sont écrites telles quelles.
//!   Un flux relu depuis un PDF existant (`Stream::raw_data`) est réécrit
//!   sans être redécodé/recompressé : c'est appelant (`document.rs`) qui
//!   décide s'il faut ou non toucher à un flux existant.

use crate::object::{Dictionary, Object};

/// Écrit `obj` en syntaxe PDF dans `out`. Ne gère pas les références
/// indirectes de haut niveau (`N G obj ... endobj`) — voir
/// `write_indirect_object` pour ça.
pub fn write_object(obj: &Object, out: &mut Vec<u8>) {
    match obj {
        Object::Null => out.extend_from_slice(b"null"),
        Object::Boolean(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Object::Integer(n) => out.extend_from_slice(n.to_string().as_bytes()),
        Object::Real(f) => out.extend_from_slice(format_real(*f).as_bytes()),
        Object::String(bytes) => write_hex_string(bytes, out),
        Object::Name(name) => write_name(name, out),
        Object::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                write_object(item, out);
            }
            out.push(b']');
        }
        Object::Dictionary(dict) => write_dictionary(dict, out),
        Object::Stream(stream) => {
            write_stream_dictionary(&stream.dict, stream.raw_data.len(), out);
            out.extend_from_slice(b"\nstream\n");
            out.extend_from_slice(&stream.raw_data);
            out.extend_from_slice(b"\nendstream");
        }
        Object::Reference(r) => {
            out.extend_from_slice(format!("{} {} R", r.num, r.gen).as_bytes());
        }
    }
}

fn write_dictionary(dict: &Dictionary, out: &mut Vec<u8>) {
    out.extend_from_slice(b"<<");
    for (key, value) in dict.iter() {
        out.push(b' ');
        write_name(key, out);
        out.push(b' ');
        write_object(value, out);
    }
    out.extend_from_slice(b" >>");
}

/// Dictionnaire d'un flux, avec `/Length` toujours égal au nombre d'octets
/// réellement écrits entre `stream` et `endstream` — AUDIT_2026-10-26.md
/// #37 : les flux créés par `pdf-edit` n'avaient pas de `/Length` (clé
/// obligatoire, ISO 32000-1 §7.3.8.2), et celui d'un flux relu pouvait être
/// une référence indirecte ou une valeur fausse que rien ne recalculait. La
/// valeur existante est donc toujours remplacée, à sa place dans l'ordre
/// trié des clés, sans cloner le dictionnaire.
fn write_stream_dictionary(dict: &Dictionary, length: usize, out: &mut Vec<u8>) {
    const LENGTH: &str = "Length";
    let write_length = |out: &mut Vec<u8>| {
        out.push(b' ');
        write_name(LENGTH, out);
        out.push(b' ');
        out.extend_from_slice(length.to_string().as_bytes());
    };
    out.extend_from_slice(b"<<");
    let mut length_written = false;
    for (key, value) in dict.iter() {
        let key = key.as_str();
        if !length_written && key >= LENGTH {
            write_length(out);
            length_written = true;
        }
        if key == LENGTH {
            continue;
        }
        out.push(b' ');
        write_name(key, out);
        out.push(b' ');
        write_object(value, out);
    }
    if !length_written {
        write_length(out);
    }
    out.extend_from_slice(b" >>");
}

/// Chiffres hexadécimaux majuscules — AUDIT_FIXES_2026-09-03.md O2 :
/// `write_name`/`write_hex_string` formataient un `format!("{b:02X}")` (donc
/// une `String` allouée) par octet ; sensible pour les flux d'apparence et
/// les chaînes UTF-16 longues, et pour `export_optimized` qui réécrit tout
/// le fichier. Une table de correspondance directe évite l'allocation.
const HEX: [u8; 16] = *b"0123456789ABCDEF";

fn write_name(name: &str, out: &mut Vec<u8>) {
    out.push(b'/');
    for &b in name.as_bytes() {
        let is_regular = b > 0x20
            && b < 0x7f
            && !matches!(
                b,
                b'/' | b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'%' | b'#'
            );
        if is_regular {
            out.push(b);
        } else {
            out.push(b'#');
            out.push(HEX[(b >> 4) as usize]);
            out.push(HEX[(b & 0x0f) as usize]);
        }
    }
}

fn write_hex_string(bytes: &[u8], out: &mut Vec<u8>) {
    out.push(b'<');
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0f) as usize]);
    }
    out.push(b'>');
}

/// Évite la notation scientifique (`1e10`), invalide en syntaxe PDF pour un
/// nombre réel — `ryu`/`{}` de Rust peut y basculer pour des valeurs
/// extrêmes, donc on formate nous-mêmes avec un nombre de décimales fixe
/// (6, largement suffisant pour des coordonnées de page) puis on retire les
/// zéros de fin superflus.
///
/// AUDIT_2026-10-26.md #38 : un `f64` non fini (`NaN`, `±inf`) était écrit
/// tel quel (`NaN`, `inf`), ce qui n'est pas un nombre PDF : le lecteur
/// voit un mot-clé inconnu et l'objet entier (une `/MediaBox`, une matrice)
/// devient illisible. Il n'existe pas de réel PDF qui représente ces
/// valeurs, il faut donc en choisir un. On écrit `0` pour les trois :
/// - pour `NaN`, aucune valeur finie n'est « plus proche » qu'une autre, et
///   `0` est l'élément neutre des translations et des épaisseurs ;
/// - pour `±inf`, borner à la plus grande valeur admise (±3.403×10³⁸,
///   ISO 32000-1 annexe C) produirait une page ou une coordonnée géante
///   que les lecteurs traitent bien plus mal qu'une valeur nulle, et
///   laisserait croire à une donnée légitime.
///
/// Le choix est fait ici, au dernier moment, pour que *tout* objet sérialisé
/// reste un PDF syntaxiquement valide ; détecter la valeur aberrante en
/// amont (et refuser l'opération) reste la responsabilité de l'appelant.
fn format_real(f: f64) -> String {
    if !f.is_finite() {
        return "0".to_string();
    }
    let mut s = format!("{f:.6}");
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    s
}

/// Écrit un objet indirect complet : `N G obj\n...\nendobj\n`.
pub fn write_indirect_object(num: u32, gen: u16, obj: &Object, out: &mut Vec<u8>) {
    out.extend_from_slice(format!("{num} {gen} obj\n").as_bytes());
    write_object(obj, out);
    out.extend_from_slice(b"\nendobj\n");
}

/// Construit un PDF **complet et autonome** à partir de zéro (pas un ajout
/// incrémental à un fichier existant, voir `document::save_incremental`
/// pour ça) — Sprint 15-16 : sert au découpage de document
/// (`pdf-edit::extract_pages`), où le fichier de sortie ne doit contenir
/// que les objets effectivement copiés.
///
/// `objects` doit couvrir une numérotation dense `1..=max` sans trou (c'est
/// le cas naturel quand les numéros viennent d'un compteur incrémenté à
/// chaque allocation, comme le fait `pdf-edit`) : tout numéro absent de
/// `1..=max` est écrit comme une entrée libre (`f`) dans la xref plutôt que
/// de faire échouer l'écriture, par robustesse.
/// `extra_trailer` : entrées ajoutées au trailer en plus de `/Size` et
/// `/Root` (`/Info`, `/ID`), qui ne peuvent pas les remplacer.
pub fn write_standalone(
    objects: &[(crate::object::ObjRef, Object)],
    root: crate::object::ObjRef,
    extra_trailer: &Dictionary,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n");

    let mut sorted: Vec<&(crate::object::ObjRef, Object)> = objects.iter().collect();
    sorted.sort_by_key(|(r, _)| r.num);

    let mut offset_by_num = std::collections::BTreeMap::new();
    for (r, obj) in &sorted {
        offset_by_num.insert(r.num, out.len());
        write_indirect_object(r.num, r.gen, obj, &mut out);
    }

    let max_num = sorted.last().map(|(r, _)| r.num).unwrap_or(0);
    let xref_offset = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", max_num + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for n in 1..=max_num {
        match offset_by_num.get(&n) {
            Some(&off) => out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes()),
            None => out.extend_from_slice(b"0000000000 65535 f \n"),
        }
    }

    let mut trailer = extra_trailer.clone();
    trailer.insert("Size", Object::Integer(max_num as i64 + 1));
    trailer.insert("Root", Object::Reference(root));
    out.extend_from_slice(b"trailer\n");
    write_object(&Object::Dictionary(trailer), &mut out);
    out.extend_from_slice(format!("\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{ObjRef, Stream};

    fn to_string(obj: &Object) -> String {
        let mut out = Vec::new();
        write_object(obj, &mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn writes_scalars() {
        assert_eq!(to_string(&Object::Null), "null");
        assert_eq!(to_string(&Object::Boolean(true)), "true");
        assert_eq!(to_string(&Object::Integer(-42)), "-42");
        assert_eq!(to_string(&Object::Real(1.5)), "1.5");
        assert_eq!(to_string(&Object::Real(2.0)), "2");
    }

    /// AUDIT_2026-10-26.md #38 : un réel non fini doit donner un nombre PDF
    /// valide (`0`, voir la doc de `format_real`), jamais `NaN`/`inf`.
    #[test]
    fn writes_non_finite_reals_as_zero() {
        assert_eq!(to_string(&Object::Real(f64::NAN)), "0");
        assert_eq!(to_string(&Object::Real(f64::INFINITY)), "0");
        assert_eq!(to_string(&Object::Real(f64::NEG_INFINITY)), "0");
        let media_box = Object::Array(vec![
            Object::Real(0.0),
            Object::Real(0.0),
            Object::Real(f64::NAN),
            Object::Real(f64::INFINITY),
        ]);
        let written = to_string(&media_box);
        assert_eq!(written, "[0 0 0 0]");
        // Et ce qui est écrit se relit comme un tableau de nombres.
        let parsed = crate::parser::Parser::new(written.as_bytes())
            .parse_object()
            .unwrap();
        let items = parsed.as_array().unwrap();
        assert!(
            items
                .iter()
                .all(|o| matches!(o, Object::Integer(_) | Object::Real(_))),
            "{items:?}"
        );
    }

    #[test]
    fn writes_string_as_hex() {
        assert_eq!(to_string(&Object::String(b"Hi".to_vec())), "<4869>");
    }

    #[test]
    fn writes_name_escaping_irregular_bytes() {
        assert_eq!(
            to_string(&Object::Name("Helvetica".to_string())),
            "/Helvetica"
        );
        assert_eq!(to_string(&Object::Name("A B".to_string())), "/A#20B");
    }

    #[test]
    fn writes_array_and_dictionary() {
        let arr = Object::Array(vec![Object::Integer(1), Object::Integer(2)]);
        assert_eq!(to_string(&arr), "[1 2]");

        let mut dict = Dictionary::new();
        dict.insert("Type", Object::Name("Page".to_string()));
        assert_eq!(to_string(&Object::Dictionary(dict)), "<< /Type /Page >>");
    }

    #[test]
    fn writes_reference() {
        assert_eq!(to_string(&Object::Reference(ObjRef::new(7, 0))), "7 0 R");
    }

    #[test]
    fn writes_stream_with_dict_and_raw_data() {
        let mut dict = Dictionary::new();
        dict.insert("Length", Object::Integer(5));
        let stream = Object::Stream(Stream {
            dict,
            raw_data: b"hello".to_vec(),
        });
        assert_eq!(
            to_string(&stream),
            "<< /Length 5 >>\nstream\nhello\nendstream"
        );
    }

    /// AUDIT_2026-10-26.md #37 : un flux créé sans `/Length` (cas de tous
    /// les flux de `pdf-edit`) doit l'avoir à l'écriture, égal à la taille
    /// réelle des données — y compris quand les données contiennent le mot
    /// `endstream`, que seul `/Length` permet de lire correctement.
    #[test]
    fn writes_length_on_a_stream_created_without_one() {
        let mut dict = Dictionary::new();
        dict.insert("Subtype", Object::Name("Image".to_string()));
        dict.insert("Filter", Object::Name("DCTDecode".to_string()));
        let data = b"\xFF\xD8 endstream \xFF\xD9".to_vec();
        let stream = Object::Stream(Stream {
            dict,
            raw_data: data.clone(),
        });
        let mut out = Vec::new();
        write_object(&stream, &mut out);
        let head = String::from_utf8_lossy(&out[..out.len().min(60)]).into_owned();
        assert!(
            head.starts_with(&format!(
                "<< /Filter /DCTDecode /Length {} /Subtype /Image >>",
                data.len()
            )),
            "{head}"
        );

        // Relu par notre parseur, le flux garde toutes ses données.
        let mut obj = Vec::new();
        write_indirect_object(1, 0, &stream, &mut obj);
        let parsed = crate::parser::Parser::new(&obj)
            .parse_indirect_object()
            .unwrap();
        match parsed.2 {
            Object::Stream(s) => assert_eq!(s.raw_data, data),
            other => panic!("expected a stream, got {other:?}"),
        }
    }

    /// Un `/Length` existant faux ou indirect est remplacé par la taille
    /// réelle, une seule fois, et `/Length` placé en dernier si c'est la
    /// plus grande clé.
    #[test]
    fn replaces_a_wrong_or_indirect_length_with_the_real_one() {
        for length in [Object::Integer(999), Object::Reference(ObjRef::new(9, 0))] {
            let mut dict = Dictionary::new();
            dict.insert("Length", length);
            dict.insert("Filter", Object::Name("FlateDecode".to_string()));
            let stream = Object::Stream(Stream {
                dict,
                raw_data: b"abc".to_vec(),
            });
            assert_eq!(
                to_string(&stream),
                "<< /Filter /FlateDecode /Length 3 >>\nstream\nabc\nendstream"
            );
        }
        let stream = Object::Stream(Stream {
            dict: Dictionary::new(),
            raw_data: Vec::new(),
        });
        assert_eq!(to_string(&stream), "<< /Length 0 >>\nstream\n\nendstream");
    }

    #[test]
    fn writes_full_indirect_object() {
        let mut out = Vec::new();
        write_indirect_object(3, 0, &Object::Integer(42), &mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "3 0 obj\n42\nendobj\n");
    }

    /// `write_standalone` doit produire un PDF réouvrable de bout en bout
    /// par `Document::open` (pas juste des octets qui "ressemblent" à du
    /// PDF) — y compris quand la numérotation a un trou (ici l'objet 2 est
    /// absent), qui doit devenir une entrée libre plutôt que de casser la
    /// xref.
    #[test]
    fn write_standalone_produces_a_document_reopenable_by_document_open() {
        let mut catalog = Dictionary::new();
        catalog.insert("Type", Object::Name("Catalog".to_string()));
        catalog.insert("Pages", Object::Reference(ObjRef::new(3, 0)));

        let mut pages = Dictionary::new();
        pages.insert("Type", Object::Name("Pages".to_string()));
        pages.insert("Kids", Object::Array(vec![]));
        pages.insert("Count", Object::Integer(0));

        let objects = vec![
            (ObjRef::new(1, 0), Object::Dictionary(catalog)),
            (ObjRef::new(3, 0), Object::Dictionary(pages)),
        ];
        let bytes = write_standalone(&objects, ObjRef::new(1, 0), &Dictionary::new());

        let doc = crate::document::Document::open(bytes).unwrap();
        assert_eq!(doc.page_count().unwrap(), 0);
        assert_eq!(
            doc.root().unwrap().get("Type").unwrap().as_name(),
            Some("Catalog")
        );
    }
}
