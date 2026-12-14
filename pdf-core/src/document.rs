//! Modèle document (arbre logique) — architecture.md §4.4.

use crate::crypt::{DecryptError, Decryptor};
use crate::error::{PdfError, Result};
use crate::filters::decode_stream;
use crate::object::{Dictionary, ObjRef, Object};
use crate::parser::Parser;
use crate::writer::{write_indirect_object, write_object};
use crate::xref::{find_startxref_offset, parse_xref_chain, XrefEntry, XrefKind, XrefTable};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

pub struct Document {
    /// `Arc<[u8]>` plutôt que `Vec<u8>` (AUDIT_FIXES_2026-09-03.md O1) : les
    /// octets d'origine sont en pratique lus une fois puis partagés entre
    /// plusieurs `Document` sur le même fichier (`pdf_app::Session::doc` et
    /// `pdf_edit::EditSession::doc` en particulier) — un `Arc` permet à
    /// l'appelant de cloner la référence (O(1)) plutôt que le contenu.
    data: Arc<[u8]>,
    xref: XrefTable,
    trailer: Dictionary,
    cache: RefCell<BTreeMap<u32, Object>>,
    /// Contexte de déchiffrement (`/Encrypt`, Sprint 22/58, voir `crypt.rs`)
    /// — `None` pour un document non chiffré.
    decryption: Option<Decryptor>,
    /// Numéros d'object stream en cours de résolution (`resolve_compressed`) —
    /// garde anti-cycle : un xref stream forgé peut déclarer un objet comme
    /// compressé dans lui-même (ou un cycle A→B→A), ce qui bouclerait
    /// indéfiniment sans cette détection (stack overflow, DoS).
    resolving_streams: RefCell<HashSet<u32>>,
    /// Forme (classique ou flux) de la section xref la plus récente du
    /// document tel qu'ouvert — voir `XrefKind` et `save_incremental`
    /// (AUDIT_FIXES_2026-09-03.md #14).
    xref_kind: XrefKind,
}

impl Document {
    /// Ouvre un document, en supposant un mot de passe utilisateur vide (le
    /// cas normal — la grande majorité des PDF "protégés" ne restreignent
    /// que l'édition/l'impression, pas l'ouverture). Pour un document dont
    /// le mot de passe utilisateur est réellement non vide, utiliser
    /// `open_with_password` — celui-ci renvoie `PdfError::IncorrectPassword`
    /// plutôt qu'un succès trompeur (voir la doc de module de `crypt` pour
    /// le bug que ça corrigeait avant le Sprint 58, `audit50quest.md` #50).
    pub fn open(data: impl Into<Arc<[u8]>>) -> Result<Self> {
        Self::open_with_password(data, b"")
    }

    /// Comme `open`, avec un mot de passe utilisateur explicite (octets
    /// bruts — encodage PDFDocEncoding/UTF-8 selon la révision, ISO
    /// 32000-1 §7.6.4.3.2 ; en pratique un mot de passe ASCII simple couvre
    /// la quasi-totalité des cas réels, pas de conversion d'encodage faite
    /// ici). Sans effet sur un document non chiffré.
    ///
    /// `data: impl Into<Arc<[u8]>>` accepte aussi bien un `Vec<u8>` que
    /// tout simplement un `Arc<[u8]>` — pour ce dernier cas, l'appelant
    /// (typiquement `pdf_app::Session::open_with_password`) peut cloner la
    /// référence plutôt que le contenu pour ouvrir plusieurs `Document` sur
    /// les mêmes octets (AUDIT_FIXES_2026-09-03.md O1).
    pub fn open_with_password(data: impl Into<Arc<[u8]>>, password: &[u8]) -> Result<Self> {
        let data = data.into();
        let (xref, trailer, xref_kind) = parse_xref_chain(&data)?;
        let mut doc = Self {
            data,
            xref,
            trailer,
            cache: RefCell::new(BTreeMap::new()),
            decryption: None,
            resolving_streams: RefCell::new(HashSet::new()),
            xref_kind,
        };

        if let Some(encrypt_obj) = doc.trailer.get("Encrypt").cloned() {
            // Résolu avant que `decryption` ne soit renseigné : correct,
            // le dictionnaire `/Encrypt` lui-même n'est jamais chiffré.
            let encrypt_dict = doc
                .get(&encrypt_obj)?
                .as_dict()
                .cloned()
                .ok_or(PdfError::UnexpectedType("Dictionary"))?;
            let encrypt_obj_num = encrypt_obj.as_reference().map(|r| r.num);
            let id0 = doc
                .trailer
                .get("ID")
                .and_then(|o| o.as_array())
                .and_then(|a| a.first())
                .and_then(|o| match o {
                    Object::String(bytes) => Some(bytes.as_slice()),
                    _ => None,
                })
                .unwrap_or(&[]);
            match Decryptor::new(&encrypt_dict, id0, encrypt_obj_num, password) {
                Ok(decryptor) => doc.decryption = Some(decryptor),
                // Gestionnaire de sécurité non standard, ou révision non
                // reconnue : on ne peut pas déchiffrer, message clair plutôt
                // que des erreurs de bas niveau trompeuses plus loin.
                Err(DecryptError::Unsupported) => return Err(PdfError::Encrypted),
                // Mot de passe incorrect (ou vide sur un document qui en
                // exige un réel) : distinct de `Encrypted` pour que
                // l'appelant (`pdf-app`/`pdf-ui`) sache qu'il peut proposer
                // de ressaisir un mot de passe plutôt qu'abandonner.
                Err(DecryptError::WrongPassword) => return Err(PdfError::IncorrectPassword),
            }
        }

        Ok(doc)
    }

    pub fn object_count(&self) -> usize {
        self.xref.entries.len()
    }

    /// Vrai si le document a un dictionnaire `/Encrypt` (chiffrement RC4/AES,
    /// quel que soit le mot de passe utilisé pour l'ouvrir). `save_incremental`
    /// écrit les nouveaux objets en clair sans mettre à jour `/Encrypt`/`/ID` :
    /// tant que ça n'est pas corrigé (AUDIT_FIXES_2026-09-03.md #6), l'édition
    /// d'un document chiffré doit être refusée en amont plutôt que produire un
    /// fichier corrompu ou une perte silencieuse des modifications.
    pub fn is_encrypted(&self) -> bool {
        self.decryption.is_some()
    }

    /// Octets bruts du fichier tel qu'ouvert (avant toute résolution
    /// d'objet). Sert à `signature.rs` pour hacher la portion `/ByteRange`
    /// d'une signature numérique, qui porte sur le fichier physique, et à
    /// `pdf-edit` pour renvoyer un document non modifié tel quel plutôt que
    /// d'y ajouter une section de mise à jour vide.
    pub fn raw_bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn trailer(&self) -> &Dictionary {
        &self.trailer
    }

    /// Résout un objet indirect par numéro (la génération n'est pas encore
    /// vérifiée : suffisant tant que les PDF avec objets libérés/réutilisés
    /// ne sont pas dans le corpus de test prioritaire). Gère à la fois les
    /// objets à offset direct et les objets compressés dans un object
    /// stream (`/Type /ObjStm`, PDF 1.5+).
    pub fn resolve(&self, r: ObjRef) -> Result<Object> {
        if let Some(cached) = self.cache.borrow().get(&r.num) {
            return Ok(cached.clone());
        }
        let entry = *self
            .xref
            .entries
            .get(&r.num)
            .ok_or(PdfError::ObjectNotFound(r.num, r.gen))?;

        let mut object = match entry {
            XrefEntry::Offset(offset) => {
                let mut parser = Parser::with_pos(&self.data, offset);
                let (_num, _gen, object) = parser.parse_indirect_object()?;
                object
            }
            XrefEntry::Compressed { stream_num, index } => {
                self.resolve_compressed(stream_num, index)?
            }
        };

        // Déchiffrement (Sprint 22, `crypt.rs`) : seulement pour les objets à
        // offset direct — un objet compressé dans un `/ObjStm` a déjà été
        // déchiffré en tant que flux quand ce dernier a lui-même été résolu
        // (voir `resolve_compressed`), il ne doit pas l'être une seconde
        // fois. Le dictionnaire `/Encrypt` lui-même n'est jamais déchiffré.
        if let Some(decryptor) = &self.decryption {
            if matches!(entry, XrefEntry::Offset(_)) && Some(r.num) != decryptor.encrypt_obj_num() {
                decryptor.decrypt_object(&mut object, r.num, r.gen);
            }
        }

        self.cache.borrow_mut().insert(r.num, object.clone());
        Ok(object)
    }

    /// Extrait l'objet d'indice `index` d'un object stream (`/Type /ObjStm`) —
    /// architecture.md §4.2. L'en-tête du flux décodé liste `/N` paires
    /// `(numéro d'objet, offset relatif à /First)`.
    fn resolve_compressed(&self, stream_num: u32, index: u32) -> Result<Object> {
        if !self.resolving_streams.borrow_mut().insert(stream_num) {
            // Déjà en cours de résolution plus haut dans la pile d'appel :
            // l'objet stream se référence lui-même (directement ou via un
            // cycle), résoudre à nouveau boucherait indéfiniment.
            return Err(PdfError::CyclicReference(stream_num));
        }
        let result = self.resolve_compressed_inner(stream_num, index);
        self.resolving_streams.borrow_mut().remove(&stream_num);
        result
    }

    fn resolve_compressed_inner(&self, stream_num: u32, index: u32) -> Result<Object> {
        let stream_obj = self.resolve(ObjRef::new(stream_num, 0))?;
        let Object::Stream(stream) = stream_obj else {
            return Err(PdfError::InvalidObject(
                0,
                format!("object {stream_num} is not an object stream"),
            ));
        };
        let n = stream.dict.get_int("N")?;
        let first = stream.dict.get_int("First")?;
        let decoded = decode_stream(&stream)?;

        // AUDIT_2026-10-26.md #35 : `/First` et les offsets de l'en-tête
        // viennent d'un flux non fiable. Un `as usize` sur un entier négatif
        // donnait `usize::MAX` (puis un débordement à l'addition : panic en
        // debug, objet lu au mauvais offset en release). Tout passe par
        // `try_from` et une addition vérifiée.
        let malformed = |what: &str| {
            PdfError::InvalidObject(0, format!("object stream {stream_num}: invalid {what}"))
        };
        let first = usize::try_from(first).map_err(|_| malformed("/First"))?;

        let mut header_parser = Parser::new(&decoded);
        let mut rel_offset = None;
        for i in 0..n {
            let _num = header_parser
                .parse_object()?
                .as_int()
                .ok_or(PdfError::UnexpectedType("Integer"))?;
            let off = header_parser
                .parse_object()?
                .as_int()
                .ok_or(PdfError::UnexpectedType("Integer"))?;
            // Le numéro d'objet (`_num`) est déjà connu via la xref.
            if u32::try_from(i).ok() == Some(index) {
                rel_offset = Some(usize::try_from(off).map_err(|_| malformed("object offset"))?);
                break;
            }
        }
        let rel_offset = rel_offset.ok_or(PdfError::ObjectNotFound(stream_num, 0))?;
        let start = first
            .checked_add(rel_offset)
            .filter(|&start| start < decoded.len())
            .ok_or_else(|| malformed("object offset"))?;

        let mut obj_parser = Parser::with_pos(&decoded, start);
        obj_parser.parse_object()
    }

    /// Retourne l'objet directement si ce n'est pas une référence, ou le
    /// résout sinon. Point d'entrée pratique pour naviguer le graphe.
    pub fn get(&self, object: &Object) -> Result<Object> {
        match object {
            Object::Reference(r) => self.resolve(*r),
            other => Ok(other.clone()),
        }
    }

    pub fn root(&self) -> Result<Dictionary> {
        let root_obj = self
            .trailer
            .get("Root")
            .ok_or_else(|| PdfError::MissingKey("Root".into()))?;
        let root = self.get(root_obj)?;
        root.as_dict()
            .cloned()
            .ok_or(PdfError::UnexpectedType("Dictionary"))
    }

    /// Nombre de pages, obtenu via un parcours réel de l'arbre `/Pages`
    /// (voir `page.rs`, Sprint 5-6) plutôt que la simple lecture de
    /// `/Count` (qui peut être absente ou incohérente sur des PDF malformés).
    pub fn page_count(&self) -> Result<usize> {
        Ok(self.pages()?.len())
    }

    pub fn metadata_dict(&self) -> Option<Dictionary> {
        let info_obj = self.trailer.get("Info")?;
        let info = self.get(info_obj).ok()?;
        info.as_dict().cloned()
    }

    /// Numéro d'objet libre pour un nouvel objet (Sprint 13-14, `pdf-edit`) :
    /// plus grand numéro déjà utilisé dans la table xref courante, +1. Ne
    /// consulte pas `/Size` du trailer (qui peut être incohérent sur un PDF
    /// malformé) — la table xref réellement résolue fait foi.
    ///
    /// AUDIT_2026-10-26.md #36 : un xref non fiable peut déclarer l'objet
    /// `u32::MAX`. `max + 1` paniquait alors en debug et revenait à 0 en
    /// release (l'objet 0 est la tête de la liste des entrées libres, jamais
    /// un objet réel). Il n'y a alors aucun numéro au-dessus des objets
    /// existants : `None`. On ne se rabat volontairement pas sur un « trou »
    /// plus bas : `pdf-edit` alloue des numéros consécutifs à partir de
    /// celui-ci et suppose qu'ils sont tous nouveaux (annulation par
    /// `split_off`), ce qu'un trou ne garantit pas.
    pub fn next_free_object_num(&self) -> Option<u32> {
        let max = self.xref.entries.keys().next_back().copied().unwrap_or(0);
        max.checked_add(1)
    }

    /// Sauvegarde incrémentale (ISO 32000-1 §7.5.6, Sprint 13-14) : ajoute
    /// `objects` (nouveaux objets **ou** mises à jour d'objets existants) à
    /// la fin du fichier original, suivis d'une nouvelle section xref
    /// classique et d'un nouveau `trailer` chaîné par `/Prev` à l'ancien
    /// `startxref` — le fichier d'origine n'est jamais modifié en place,
    /// seulement complété (`append`), ce qui rend l'opération sûre même en
    /// cas d'échec à mi-chemin (le fichier original reste un PDF valide en
    /// préfixe). Retourne les octets complets du nouveau fichier ; c'est
    /// l'appelant qui les écrit sur disque.
    pub fn save_incremental(&self, objects: &[(ObjRef, Object)]) -> Result<Vec<u8>> {
        let prev_offset = find_startxref_offset(&self.data)?;
        let root_obj = self
            .trailer
            .get("Root")
            .cloned()
            .ok_or_else(|| PdfError::MissingKey("Root".into()))?;

        // `to_vec()`, pas `self.data.clone()` : `data` est un `Arc<[u8]>`
        // (partagé, immuable) depuis AUDIT_FIXES_2026-09-03.md O1 — cloner
        // l'`Arc` ne donnerait qu'une référence de plus, pas un tampon
        // mutable dans lequel ajouter les nouveaux objets ci-dessous.
        let mut out = self.data.to_vec();
        if !out.ends_with(b"\n") {
            out.push(b'\n');
        }

        // AUDIT_2026-10-26.md #39 : la génération de chaque objet réécrit
        // (`r.gen`) est gardée jusqu'à son entrée xref. Elle était écrite
        // dans l'en-tête `N G obj` mais toujours à 0 dans la xref : les
        // références `N G R` ne correspondaient plus à l'entrée, et un lecteur
        // strict (pdf.js : « Inconsistent generation in XRef ») rejetait
        // l'objet.
        let mut offsets: Vec<XrefRow> = Vec::with_capacity(objects.len());
        for (r, obj) in objects {
            offsets.push(XrefRow {
                num: r.num,
                gen: r.gen,
                offset: out.len(),
            });
            write_indirect_object(r.num, r.gen, obj, &mut out);
        }
        offsets.sort_by_key(|row| row.num);

        let max_existing = self.xref.entries.keys().copied().max().unwrap_or(0);
        let max_new = offsets.last().map(|row| row.num).unwrap_or(0);
        // `/Size` (et le numéro du flux xref) = plus grand numéro + 1 : un
        // document qui utilise déjà `u32::MAX` n'en a plus (#36).
        let after_max = max_existing.max(max_new).checked_add(1).ok_or_else(|| {
            PdfError::InvalidXref("no object number left above the existing ones".into())
        })?;

        match self.xref_kind {
            XrefKind::Classic => {
                let xref_offset = out.len();
                out.extend_from_slice(b"xref\n");
                for (start_num, group) in xref_row_groups(&offsets) {
                    out.extend_from_slice(format!("{start_num} {}\n", group.len()).as_bytes());
                    for &XrefRow { gen, offset, .. } in group {
                        // Format ISO 32000-1 §7.5.4 : 10 chiffres, espace, 5
                        // chiffres, espace, 'n', espace, fin de ligne (20
                        // octets) — notre propre parseur ne l'exige pas (il
                        // tokenise plutôt que de lire à largeur fixe) mais
                        // d'autres lecteurs si.
                        out.extend_from_slice(format!("{offset:010} {gen:05} n \n").as_bytes());
                    }
                }

                let size = after_max;
                let mut trailer_dict = Dictionary::new();
                trailer_dict.insert("Size", Object::Integer(size as i64));
                trailer_dict.insert("Root", root_obj);
                trailer_dict.insert("Prev", Object::Integer(prev_offset as i64));
                self.copy_id_and_info(&mut trailer_dict);

                out.extend_from_slice(b"trailer\n");
                write_object(&Object::Dictionary(trailer_dict), &mut out);
                out.extend_from_slice(format!("\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
            }
            XrefKind::Stream => {
                // ISO 32000-1 §7.5.8 : une mise à jour incrémentale d'un
                // document dont la dernière section xref est déjà un flux
                // doit elle-même être un flux, pas une table classique
                // chaînée par `/Prev` vers un flux (AUDIT_FIXES_2026-09-03.md
                // #14) — tolérée par notre propre parseur, mais pas garantie
                // par la spec, et refusée/« réparée » par des lecteurs
                // stricts.
                let xref_obj_num = after_max;
                let size = xref_obj_num.checked_add(1).ok_or_else(|| {
                    PdfError::InvalidXref("no object number left for the xref stream".into())
                })?;

                let xref_offset = out.len();
                let mut all_offsets = offsets;
                // Le flux xref lui-même est un nouvel objet, génération 0.
                all_offsets.push(XrefRow {
                    num: xref_obj_num,
                    gen: 0,
                    offset: xref_offset,
                });

                let mut index = Vec::new();
                let mut raw = Vec::new();
                for (start_num, group) in xref_row_groups(&all_offsets) {
                    index.push(Object::Integer(start_num as i64));
                    index.push(Object::Integer(group.len() as i64));
                    for &XrefRow { gen, offset, .. } in group {
                        // `/W [1 4 2]` : l'offset tient sur 4 octets. Au-delà
                        // de 4 Gio, `as u32` l'aurait tronqué en silence.
                        let offset = u32::try_from(offset).map_err(|_| {
                            PdfError::InvalidXref(
                                "file too large for a 4-byte xref stream offset".into(),
                            )
                        })?;
                        raw.push(1u8); // type 1 : objet non compressé, offset direct.
                        raw.extend_from_slice(&offset.to_be_bytes());
                        raw.extend_from_slice(&gen.to_be_bytes());
                    }
                }

                let mut xref_dict = Dictionary::new();
                xref_dict.insert("Type", Object::Name("XRef".to_string()));
                xref_dict.insert(
                    "W",
                    Object::Array(vec![
                        Object::Integer(1),
                        Object::Integer(4),
                        Object::Integer(2),
                    ]),
                );
                xref_dict.insert("Index", Object::Array(index));
                xref_dict.insert("Size", Object::Integer(size as i64));
                xref_dict.insert("Root", root_obj);
                xref_dict.insert("Prev", Object::Integer(prev_offset as i64));
                self.copy_id_and_info(&mut xref_dict);
                xref_dict.insert("Length", Object::Integer(raw.len() as i64));

                write_indirect_object(
                    xref_obj_num,
                    0,
                    &Object::Stream(crate::object::Stream {
                        dict: xref_dict,
                        raw_data: raw,
                    }),
                    &mut out,
                );
                out.extend_from_slice(format!("\nstartxref\n{xref_offset}\n%%EOF\n").as_bytes());
            }
        }

        Ok(out)
    }

    /// Recopie `/ID` et `/Info` du trailer fusionné (voir `parse_xref_chain`)
    /// vers `dict`, s'ils sont présents — un lecteur strict peut exiger `/ID`
    /// sur toute mise à jour incrémentale (AUDIT_FIXES_2026-09-03.md #14) ;
    /// ne régénère pas le second élément d'`/ID` (recommandé par ISO 32000-1
    /// §14.4 à chaque révision, mais pas requis, et hors périmètre de ce
    /// correctif — voir sa doc).
    fn copy_id_and_info(&self, dict: &mut Dictionary) {
        if let Some(id) = self.trailer.get("ID") {
            dict.insert("ID", id.clone());
        }
        if let Some(info) = self.trailer.get("Info") {
            dict.insert("Info", info.clone());
        }
    }
}

/// Groupe `offsets` (déjà trié par numéro d'objet) en plages contiguës,
/// telles qu'attendues par une section xref classique (`N count`) ou l'entrée
/// `/Index` d'un flux xref — factorisé entre les deux formats
/// (`save_incremental`).
fn xref_row_groups(offsets: &[XrefRow]) -> Vec<(u32, &[XrefRow])> {
    let mut groups = Vec::new();
    let mut i = 0;
    while i < offsets.len() {
        let mut j = i;
        while j + 1 < offsets.len() && offsets[j].num.checked_add(1) == Some(offsets[j + 1].num) {
            j += 1;
        }
        groups.push((offsets[i].num, &offsets[i..=j]));
        i = j + 1;
    }
    groups
}

/// Une entrée « en service » d'une section xref écrite par
/// `save_incremental` : numéro, génération et offset de l'objet.
#[derive(Debug, Clone, Copy)]
struct XrefRow {
    num: u32,
    gen: u16,
    offset: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Concatène les glyphes résolus en Unicode d'une `DisplayList`, dans
    /// l'ordre d'émission — même technique que `pdf-cli render-info`
    /// ("Recovered text"), en local pour ne pas faire dépendre `pdf-core`
    /// de `pdf-text` (qui dépend déjà de `pdf-core`, pas l'inverse).
    fn recovered_text_for_test(display: &crate::display::DisplayList) -> String {
        display
            .items
            .iter()
            .filter_map(|item| match item {
                crate::display::DisplayItem::Glyph { unicode, .. } => *unicode,
                _ => None,
            })
            .collect()
    }

    /// PDF minimal valide (une page vide) construit à la main pour les tests
    /// end-to-end. Offsets calculés pour correspondre à la xref ci-dessous.
    fn minimal_pdf() -> Vec<u8> {
        let body = concat!(
            "%PDF-1.7\n",
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
            "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
        );
        let mut bytes = body.as_bytes().to_vec();

        // Calcule les offsets réels de chaque "N 0 obj".
        let offset_of = |data: &[u8], needle: &str| -> usize {
            data.windows(needle.len())
                .position(|w| w == needle.as_bytes())
                .unwrap()
        };
        let off1 = offset_of(&bytes, "1 0 obj");
        let off2 = offset_of(&bytes, "2 0 obj");
        let off3 = offset_of(&bytes, "3 0 obj");

        let xref_offset = bytes.len();
        let xref = format!(
            "xref\n0 4\n0000000000 65535 f \n{:010} 00000 n \n{:010} 00000 n \n{:010} 00000 n \ntrailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{}\n%%EOF",
            off1, off2, off3, xref_offset
        );
        bytes.extend_from_slice(xref.as_bytes());
        bytes
    }

    /// `AUDIT_FIXES.md` #1 : un xref stream forgé peut déclarer un objet
    /// comme compressé dans lui-même (`resolve(N)` -> `resolve_compressed(N)`
    /// -> `resolve(N)` -> ...). Avant le correctif, ceci récursait
    /// indéfiniment jusqu'au stack overflow ; on vérifie ici que `resolve`
    /// renvoie une erreur `CyclicReference` au lieu de crasher.
    #[test]
    fn resolve_rejects_object_stream_that_references_itself() {
        let mut xref = XrefTable::default();
        xref.entries.insert(
            5,
            XrefEntry::Compressed {
                stream_num: 5,
                index: 0,
            },
        );
        let doc = Document {
            data: Arc::from(Vec::new()),
            xref,
            trailer: Dictionary::new(),
            cache: RefCell::new(BTreeMap::new()),
            decryption: None,
            resolving_streams: RefCell::new(HashSet::new()),
            xref_kind: XrefKind::Classic,
        };

        let err = doc.resolve(ObjRef::new(5, 0)).unwrap_err();
        assert!(matches!(err, PdfError::CyclicReference(5)));
    }

    /// Même défaut que ci-dessus, mais sur un cycle à deux objets (A -> B ->
    /// A) plutôt qu'une auto-référence directe.
    #[test]
    fn resolve_rejects_two_object_reference_cycle() {
        let mut xref = XrefTable::default();
        xref.entries.insert(
            1,
            XrefEntry::Compressed {
                stream_num: 2,
                index: 0,
            },
        );
        xref.entries.insert(
            2,
            XrefEntry::Compressed {
                stream_num: 1,
                index: 0,
            },
        );
        let doc = Document {
            data: Arc::from(Vec::new()),
            xref,
            trailer: Dictionary::new(),
            cache: RefCell::new(BTreeMap::new()),
            decryption: None,
            resolving_streams: RefCell::new(HashSet::new()),
            xref_kind: XrefKind::Classic,
        };

        let err = doc.resolve(ObjRef::new(1, 0)).unwrap_err();
        assert!(matches!(err, PdfError::CyclicReference(_)));
    }

    /// Document dont l'objet 4 est un object stream (non compressé) placé à
    /// l'offset 0 de `data`, et l'objet 5 l'objet d'indice 0 de ce flux.
    fn doc_with_object_stream(first: i64, header: &str, body: &str) -> Document {
        let payload = format!("{header}{body}");
        let data = format!(
            "4 0 obj\n<< /Type /ObjStm /N 1 /First {first} /Length {} >>\nstream\n{payload}\nendstream\nendobj\n",
            payload.len()
        );
        let mut xref = XrefTable::default();
        xref.entries.insert(4, XrefEntry::Offset(0));
        xref.entries.insert(
            5,
            XrefEntry::Compressed {
                stream_num: 4,
                index: 0,
            },
        );
        Document {
            data: Arc::from(data.into_bytes()),
            xref,
            trailer: Dictionary::new(),
            cache: RefCell::new(BTreeMap::new()),
            decryption: None,
            resolving_streams: RefCell::new(HashSet::new()),
            xref_kind: XrefKind::Classic,
        }
    }

    /// Témoin des tests #35 ci-dessous : un object stream bien formé se lit.
    #[test]
    fn resolve_reads_an_object_from_a_well_formed_object_stream() {
        let doc = doc_with_object_stream(4, "5 0 ", "42");
        assert_eq!(doc.resolve(ObjRef::new(5, 0)).unwrap().as_int(), Some(42));
    }

    /// AUDIT_2026-10-26.md #35 : `/First` négatif. `-1 as usize` valait
    /// `usize::MAX`, et l'ajout de l'offset relatif débordait (panic en
    /// debug) ; il faut une erreur, pas un panic ni une lecture décalée.
    #[test]
    fn resolve_rejects_a_negative_object_stream_first_offset() {
        let doc = doc_with_object_stream(-1, "5 3 ", "42");
        let err = doc.resolve(ObjRef::new(5, 0)).unwrap_err();
        assert!(
            matches!(&err, PdfError::InvalidObject(_, msg) if msg.contains("object stream 4")),
            "{err:?}"
        );
    }

    /// AUDIT_2026-10-26.md #35 : offset relatif négatif dans l'en-tête de
    /// l'object stream (même débordement que ci-dessus, par l'autre terme).
    #[test]
    fn resolve_rejects_a_negative_relative_offset_in_an_object_stream() {
        let doc = doc_with_object_stream(6, "5 -1 ", "42");
        let err = doc.resolve(ObjRef::new(5, 0)).unwrap_err();
        assert!(
            matches!(&err, PdfError::InvalidObject(_, msg) if msg.contains("object stream 4")),
            "{err:?}"
        );
    }

    /// AUDIT_2026-10-26.md #35 : `/First` + offset positifs mais hors du
    /// flux décodé (ici proche de `2^64`) : erreur explicite, pas de lecture
    /// à une position arbitraire.
    #[test]
    fn resolve_rejects_an_object_stream_offset_past_the_end() {
        let doc = doc_with_object_stream(i64::MAX, &format!("5 {} ", i64::MAX), "42");
        let err = doc.resolve(ObjRef::new(5, 0)).unwrap_err();
        assert!(
            matches!(&err, PdfError::InvalidObject(_, msg) if msg.contains("object stream 4")),
            "{err:?}"
        );
    }

    /// AUDIT_2026-10-26.md #36 : un xref déclarant l'objet `u32::MAX` faisait
    /// déborder `max + 1` (panic en debug, retour à l'objet 0 en release).
    /// Aucun numéro n'existe au-dessus : `None`, même s'il y a des trous.
    #[test]
    fn next_free_object_num_does_not_overflow_on_u32_max() {
        let mut doc = Document::open(minimal_pdf()).unwrap();
        doc.xref.entries.remove(&2);
        doc.xref.entries.insert(u32::MAX, XrefEntry::Offset(0));
        assert_eq!(doc.next_free_object_num(), None);

        doc.xref.entries.remove(&u32::MAX);
        doc.xref.entries.insert(u32::MAX - 1, XrefEntry::Offset(0));
        assert_eq!(doc.next_free_object_num(), Some(u32::MAX));
    }

    /// Le cas ordinaire de `next_free_object_num` reste `max + 1`, même s'il
    /// existe des trous plus bas.
    #[test]
    fn next_free_object_num_is_max_plus_one_without_overflow() {
        let mut doc = Document::open(minimal_pdf()).unwrap();
        doc.xref.entries.remove(&2);
        assert_eq!(doc.next_free_object_num(), Some(4));
    }

    #[test]
    fn opens_minimal_pdf_and_resolves_page_count() {
        let doc = Document::open(minimal_pdf()).unwrap();
        assert_eq!(doc.object_count(), 3);
        assert_eq!(doc.page_count().unwrap(), 1);
        let root = doc.root().unwrap();
        assert_eq!(root.get("Type").unwrap().as_name(), Some("Catalog"));
    }

    /// Sprint 13-14 : sauvegarde incrémentale — ajoute un nouvel objet (une
    /// "annotation" simplifiée à un seul entier, le contenu réel importe peu
    /// ici) et met à jour la page existante pour y pointer, puis vérifie
    /// qu'une réouverture complète du fichier obtenu retrouve les deux :
    /// l'objet existant modifié **et** le nouvel objet, sans avoir touché
    /// à un seul octet du fichier original (préfixe inchangé).
    #[test]
    fn save_incremental_appends_new_and_updated_objects_readable_after_reopen() {
        let original = minimal_pdf();
        let doc = Document::open(original.clone()).unwrap();
        let next_num = doc.next_free_object_num().unwrap();
        assert_eq!(next_num, 4, "objects 1..3 already used by minimal_pdf()");

        // Nouvel objet, numéro jamais vu dans le fichier original.
        let new_marker = Object::Integer(999);
        let new_ref = ObjRef::new(next_num, 0);

        // Objet existant (la page, numéro 3) mis à jour pour référencer le
        // nouvel objet — simule ce que ferait une vraie annotation ajoutée
        // à `/Annots`.
        let mut updated_page = doc
            .resolve(ObjRef::new(3, 0))
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        updated_page.insert("Marker", Object::Reference(new_ref));

        let new_bytes = doc
            .save_incremental(&[
                (new_ref, new_marker),
                (ObjRef::new(3, 0), Object::Dictionary(updated_page)),
            ])
            .unwrap();

        assert!(
            new_bytes.starts_with(&original),
            "incremental save must never rewrite the original file bytes, only append"
        );

        let reopened = Document::open(new_bytes).unwrap();
        assert_eq!(reopened.page_count().unwrap(), 1);

        let page = reopened.page(0).unwrap();
        let marker_ref = page.dict.get("Marker").unwrap().as_reference().unwrap();
        assert_eq!(marker_ref, new_ref);
        let marker_value = reopened.resolve(marker_ref).unwrap();
        assert_eq!(marker_value.as_int(), Some(999));
    }

    /// AUDIT_2026-10-26.md #39 : un objet de génération 1 (`4 1 obj`, entrée
    /// xref `… 00001 n`, référencé par `4 1 R`) réécrit par une sauvegarde
    /// incrémentale doit garder sa génération dans l'en-tête *et* dans la
    /// nouvelle ligne xref ; celle-ci affichait toujours `00000`.
    #[test]
    fn save_incremental_keeps_the_generation_in_a_classic_xref_row() {
        let mut bytes = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for body in [
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
            "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Marker 4 1 R >>\nendobj\n",
            "4 1 obj\n1\nendobj\n",
        ] {
            offsets.push(bytes.len());
            bytes.extend_from_slice(body.as_bytes());
        }
        let xref_offset = bytes.len();
        bytes.extend_from_slice(
            format!(
                "xref\n0 5\n0000000000 65535 f \n{:010} 00000 n \n{:010} 00000 n \n\
                 {:010} 00000 n \n{:010} 00001 n \ntrailer\n<< /Size 5 /Root 1 0 R >>\n\
                 startxref\n{xref_offset}\n%%EOF\n",
                offsets[0], offsets[1], offsets[2], offsets[3]
            )
            .as_bytes(),
        );
        let doc = Document::open(bytes.clone()).unwrap();

        let new_bytes = doc
            .save_incremental(&[(ObjRef::new(4, 1), Object::Integer(7))])
            .unwrap();
        let appended = String::from_utf8_lossy(&new_bytes[bytes.len()..]).into_owned();
        assert!(appended.contains("4 1 obj\n7\nendobj"), "{appended}");
        let row = appended
            .lines()
            .skip_while(|l| *l != "4 1")
            .nth(1)
            .unwrap_or_default();
        assert!(
            row.ends_with(" 00001 n "),
            "xref row for 4 1: {row:?} in {appended}"
        );

        let reopened = Document::open(new_bytes).unwrap();
        assert_eq!(
            reopened.resolve(ObjRef::new(4, 1)).unwrap().as_int(),
            Some(7)
        );
    }

    /// `/Size` = plus grand numéro + 1 débordait (panic en debug) si la xref
    /// déclarait l'objet `u32::MAX` ; la sauvegarde doit échouer proprement.
    #[test]
    fn save_incremental_rejects_a_document_already_using_u32_max() {
        let mut doc = Document::open(minimal_pdf()).unwrap();
        doc.xref.entries.insert(u32::MAX, XrefEntry::Offset(0));
        let err = doc
            .save_incremental(&[(ObjRef::new(3, 0), Object::Integer(1))])
            .unwrap_err();
        assert!(matches!(err, PdfError::InvalidXref(_)), "{err:?}");
    }

    /// AUDIT_2026-10-26.md #39, même chose pour un document à flux xref : le
    /// champ génération (2 octets, `/W [1 4 2]`) de la ligne de l'objet
    /// réécrit doit valoir 1 ; celle du flux xref lui-même reste à 0.
    #[test]
    fn save_incremental_keeps_the_generation_in_an_xref_stream_row() {
        let original = include_bytes!("../tests/fixtures/multipage_xref_stream.pdf").to_vec();
        let doc = Document::open(original).unwrap();
        let num = *doc.xref.entries.keys().next().unwrap();

        let new_bytes = doc
            .save_incremental(&[(ObjRef::new(num, 1), Object::Integer(7))])
            .unwrap();
        let xref_offset = find_startxref_offset(&new_bytes).unwrap();
        let (xref_num, _, xref_obj) = Parser::with_pos(&new_bytes, xref_offset)
            .parse_indirect_object()
            .unwrap();
        let Object::Stream(xref_stream) = xref_obj else {
            panic!("expected an xref stream");
        };
        let index: Vec<i64> = xref_stream
            .dict
            .get("Index")
            .and_then(|o| o.as_array())
            .unwrap()
            .iter()
            .map(|o| o.as_int().unwrap())
            .collect();
        let mut gens = BTreeMap::new();
        let (rows, _) = xref_stream.raw_data.as_chunks::<7>();
        let mut rows = rows.iter();
        let (pairs, _) = index.as_chunks::<2>();
        for &[start, count] in pairs {
            for k in 0..count {
                let row = rows.next().unwrap();
                let gen = u16::from_be_bytes([row[5], row[6]]);
                gens.insert(u32::try_from(start + k).unwrap(), gen);
            }
        }
        assert_eq!(gens.get(&num), Some(&1), "{gens:?}");
        assert_eq!(gens.get(&xref_num), Some(&0), "{gens:?}");
    }

    /// AUDIT_FIXES_2026-09-03.md #14 : une sauvegarde incrémentale sur un
    /// document dont la dernière section xref est déjà un flux (`/Type
    /// /XRef`) doit elle-même écrire un flux xref — pas une table classique
    /// chaînée par `/Prev` vers un flux, tolérée par notre propre parseur
    /// mais pas garantie par ISO 32000-1 §7.5.8.
    #[test]
    fn save_incremental_on_an_xref_stream_document_writes_another_xref_stream() {
        let original = include_bytes!("../tests/fixtures/multipage_xref_stream.pdf").to_vec();
        let doc = Document::open(original.clone()).unwrap();
        let next_num = doc.next_free_object_num().unwrap();

        let new_bytes = doc
            .save_incremental(&[(ObjRef::new(next_num, 0), Object::Integer(42))])
            .unwrap();
        assert!(new_bytes.starts_with(&original));

        // La dernière section (`startxref`) doit pointer sur un objet
        // `<< /Type /XRef ... >>`, pas sur le mot-clé `xref` d'une table
        // classique. `find_startxref_offset` renvoie déjà l'entier lu après
        // le mot-clé `startxref` (l'offset visé), pas la position du
        // mot-clé lui-même.
        let xref_offset = find_startxref_offset(&new_bytes).unwrap();
        let tail = &new_bytes[xref_offset..];
        let tail_str = String::from_utf8_lossy(&tail[..tail.len().min(200)]);
        assert!(
            tail_str.contains("/Type") && tail_str.contains("/XRef"),
            "the last xref section must be a stream object, got: {tail_str:?}"
        );

        let reopened = Document::open(new_bytes).unwrap();
        assert_eq!(reopened.page_count().unwrap(), doc.page_count().unwrap());
        assert!(
            reopened.trailer.get("ID").is_some(),
            "the merged trailer must still carry /ID after an incremental save"
        );
    }

    /// AUDIT_FIXES_2026-09-03.md O1 : `Document::open`/`open_with_password`
    /// accepte un `Arc<[u8]>` déjà construit par l'appelant (pas seulement
    /// un `Vec<u8>` fraîchement lu) — condition nécessaire pour que
    /// `pdf_app::Session` puisse ouvrir son propre `Document` et celui
    /// d'`EditSession` sur les *mêmes* octets sans les dupliquer. Vérifié
    /// ici par `Arc::strong_count` : deux `Document` construits à partir de
    /// clones du même `Arc` doivent tous deux garder la référence en vie,
    /// pas en faire chacun une copie indépendante.
    #[test]
    fn open_shares_the_underlying_bytes_via_arc_rather_than_copying() {
        let bytes: Arc<[u8]> = minimal_pdf().into();
        assert_eq!(Arc::strong_count(&bytes), 1);

        let doc1 = Document::open(bytes.clone()).unwrap();
        assert_eq!(Arc::strong_count(&bytes), 2);

        let doc2 = Document::open(bytes.clone()).unwrap();
        assert_eq!(Arc::strong_count(&bytes), 3);

        assert_eq!(doc1.page_count().unwrap(), doc2.page_count().unwrap());

        drop(doc1);
        assert_eq!(Arc::strong_count(&bytes), 2);
        drop(doc2);
        assert_eq!(Arc::strong_count(&bytes), 1);
    }

    #[test]
    fn falls_back_to_reconstruction_without_valid_xref() {
        // Même contenu d'objets, mais xref/trailer volontairement absents :
        // le scanner de secours doit tout de même trouver les objets, même
        // si sans trailer explicite le Root/page_count restent indisponibles.
        let body = concat!(
            "%PDF-1.7\n",
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
            "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        let broken = body.as_bytes().to_vec();
        let doc = Document::open(broken).unwrap();
        assert_eq!(doc.object_count(), 2);
    }

    /// Fixtures réels (générés via reportlab + pikepdf, voir
    /// `tests/fixtures/README.md`) couvrant xref classique, cross-reference
    /// streams + object streams (PDF 1.5+), et un fichier corrompu.
    #[test]
    fn opens_real_pdf_with_classic_xref() {
        let bytes = include_bytes!("../tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        assert_eq!(doc.page_count().unwrap(), 5);
    }

    #[test]
    fn opens_real_pdf_with_xref_stream_and_object_streams() {
        let bytes = include_bytes!("../tests/fixtures/multipage_xref_stream.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        assert_eq!(doc.page_count().unwrap(), 5);
        let root = doc.root().unwrap();
        assert_eq!(root.get("Type").unwrap().as_name(), Some("Catalog"));
    }

    #[test]
    fn recovers_real_pdf_missing_xref_via_catalog_scan() {
        let bytes = include_bytes!("../tests/fixtures/corrupted_missing_xref.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        assert_eq!(doc.page_count().unwrap(), 5);
    }

    /// Corpus élargi (voir `tests/fixtures/README.md`) : PDF avec des
    /// caractéristiques avancées non encore supportées nativement, mais qui
    /// doivent au moins s'ouvrir sans paniquer et donner un comportement
    /// documenté (succès dégradé ou erreur claire, jamais un panic ou une
    /// erreur de bas niveau trompeuse).
    #[test]
    fn opens_pdf_with_rotate_and_exposes_it_on_the_page() {
        let bytes = include_bytes!("../tests/fixtures/rotated_page.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        assert_eq!(page.rotate, 90);
    }

    #[test]
    fn opens_pdf_with_acroform_without_crashing() {
        // Le champ de formulaire n'est pas rendu comme un widget interactif
        // (pdf-edit ne gère pas encore les AcroForm), mais le texte de la
        // page doit tout de même être extrait normalement : le formulaire
        // ne doit pas faire échouer le reste du pipeline.
        let bytes = include_bytes!("../tests/fixtures/acroform_textfield.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        assert_eq!(doc.page_count().unwrap(), 1);
        let root = doc.root().unwrap();
        assert!(
            root.get("AcroForm").is_some(),
            "fixture should actually contain an AcroForm entry"
        );
    }

    /// `/Encrypt` (RC4/AES) n'est pas supporté : `Document::open` doit
    /// échouer avec une erreur claire (`PdfError::Encrypted`), pas avec un
    /// message de bas niveau trompeur comme une erreur `FlateDecode` sur du
    /// contenu resté chiffré.
    #[test]
    fn opens_and_decrypts_an_aes128_encrypted_pdf_with_empty_user_password() {
        // Malgré son nom (`pdf-core/tests/fixtures/README.md` documentait
        // l'intention "RC4 40 bits", voir sa note de correction), ce fixture
        // est en réalité chiffré `/V 4 /R 4` avec un filtre de chiffrement
        // `/CFM /AESV2` (AES-128-CBC) — pikepdf choisit AES par défaut pour
        // `R=4` sans `aes=False` explicite. Sert malgré tout de test de
        // bout en bout pour la dérivation de clé Algorithme 2 (ISO 32000-1
        // §7.6.3.3) + AES-128, avec mot de passe utilisateur vide.
        let bytes = include_bytes!("../tests/fixtures/encrypted_rc4.pdf").to_vec();
        let doc = Document::open(bytes).expect("should decrypt with the empty user password");
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display =
            crate::interp::Interpreter::run_page(&doc, page.resources.clone(), &content).unwrap();
        let text = recovered_text_for_test(&display);
        assert_eq!(
            text, "Encrypted PDF test - if you can read this, decryption worked",
            "decrypted content stream must produce the original plaintext"
        );
    }

    /// Symétrique pour la révision 6 (AES-256, "hardened hash" ISO 32000-2
    /// Annexe C) plutôt que la révision 4 (AES-128) déjà couverte : les deux
    /// chemins de dérivation de clé (Algorithme 2 classique vs Algorithme
    /// 2.A/2.B) doivent produire un déchiffrement correct, pas seulement le
    /// premier rencontré.
    #[test]
    fn opens_and_decrypts_an_aes256_r6_encrypted_pdf_with_empty_user_password() {
        let bytes = include_bytes!("../tests/fixtures/encrypted_aes256.pdf").to_vec();
        let doc = Document::open(bytes).expect("should decrypt with the empty user password");
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display =
            crate::interp::Interpreter::run_page(&doc, page.resources.clone(), &content).unwrap();
        let text = recovered_text_for_test(&display);
        assert_eq!(
            text, "AES-256 encrypted PDF test",
            "decrypted content stream must produce the original plaintext"
        );
    }

    /// Sprint 58 (`audit50quest.md` #50) : un mot de passe utilisateur réel
    /// (pas vide) fonctionne bout en bout via `open_with_password`, et
    /// `Document::open` (mot de passe vide implicite) échoue proprement sur
    /// le même fichier avec `PdfError::IncorrectPassword` plutôt qu'un
    /// contenu déchiffré silencieusement corrompu (le bug documenté dans
    /// `crypt.rs` avant cette passe).
    #[test]
    fn opens_an_aes128_encrypted_pdf_with_a_real_non_empty_user_password() {
        let bytes = include_bytes!("../tests/fixtures/encrypted_user_password.pdf").to_vec();

        let doc = Document::open_with_password(bytes.clone(), b"secret123")
            .expect("should decrypt with the correct non-empty user password");
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display =
            crate::interp::Interpreter::run_page(&doc, page.resources.clone(), &content).unwrap();
        let text = recovered_text_for_test(&display);
        assert_eq!(
            text,
            "Password protected PDF test - if you can read this, the password worked"
        );

        let wrong = Document::open_with_password(bytes.clone(), b"wrong-password");
        assert!(matches!(wrong, Err(PdfError::IncorrectPassword)));

        let empty = Document::open(bytes);
        assert!(matches!(empty, Err(PdfError::IncorrectPassword)));
    }

    /// Trois mises à jour incrémentales chaînées (`/Prev -> /Prev -> /Prev`),
    /// contre le seul niveau simple déjà couvert par
    /// `corrupted_missing_xref.pdf` : la chaîne complète doit rester
    /// résolvable et le contenu de chaque révision (accumulé, pas remplacé)
    /// doit rester lisible.
    #[test]
    fn resolves_a_three_level_incremental_update_chain() {
        let bytes = include_bytes!("../tests/fixtures/incremental_updates_chain.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        assert_eq!(doc.page_count().unwrap(), 1);
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let text = String::from_utf8_lossy(&content);
        for revision in ["Revision 1", "Revision 2", "Revision 3", "Revision 4"] {
            assert!(
                text.contains(revision),
                "expected content stream to contain '{revision}', got: {text}"
            );
        }
    }

    /// Un document dont chaque page a une `/MediaBox` différente (portrait
    /// Letter, paysage A4, carré) doit ouvrir et exposer la bonne taille par
    /// page — condition posée par la limitation connue du défilement continu
    /// de `pdf-ui` (hauteur de ligne dérivée de la page 0 uniquement, voir
    /// sprint.md Sprint 9-10).
    #[test]
    fn opens_document_with_differently_sized_pages() {
        let bytes = include_bytes!("../tests/fixtures/landscape_mixed_page_sizes.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        assert_eq!(doc.page_count().unwrap(), 3);
        assert_eq!(doc.page(0).unwrap().media_box, [0.0, 0.0, 612.0, 792.0]);
        assert_eq!(doc.page(1).unwrap().media_box, [0.0, 0.0, 841.0, 595.0]);
        assert_eq!(doc.page(2).unwrap().media_box, [0.0, 0.0, 300.0, 300.0]);
    }

    /// PDF avec un `/Length` de flux de contenu délibérément trop court
    /// (erreur d'auteurs réelle courante), différente de la corruption déjà
    /// couverte (xref tronquée) : le parseur doit retrouver la fin réelle du
    /// flux via `endstream` plutôt que de tronquer silencieusement le
    /// contenu à la valeur (fausse) de `/Length`.
    #[test]
    fn recovers_full_stream_content_despite_a_wrong_length_entry() {
        let bytes = include_bytes!("../tests/fixtures/malformed_wrong_length.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let text = String::from_utf8_lossy(&content);
        assert!(
            text.contains("ET"),
            "expected the full content stream (including its closing ET) to be recovered, got: {text}"
        );
    }

    /// `/ColorSpace /Indexed` sur une image n'est pas supporté
    /// (`image.rs::resolve_color_space`) : ouvrir le document et interpréter
    /// la page ne doit pas planter, et l'image doit apparaître dans la
    /// `DisplayList` avec `pixels: None` (dégradation gracieuse déjà
    /// documentée) plutôt que de faire échouer toute la page.
    #[test]
    fn indexed_color_space_image_degrades_gracefully_instead_of_crashing() {
        let bytes = include_bytes!("../tests/fixtures/indexed_color_image.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display =
            crate::interp::Interpreter::run_page(&doc, page.resources.clone(), &content).unwrap();
        let images: Vec<&crate::display::DisplayItem> = display
            .items
            .iter()
            .filter(|i| matches!(i, crate::display::DisplayItem::Image { .. }))
            .collect();
        assert_eq!(images.len(), 1);
        let crate::display::DisplayItem::Image { pixels, .. } = images[0] else {
            unreachable!()
        };
        assert!(
            pixels.is_none(),
            "Indexed color space is not supported yet — expected no decoded pixels"
        );
    }

    #[test]
    fn opens_pdf_with_embedded_cjk_font_without_crashing() {
        // Texte CJK dessiné avec une police TrueType embarquée (Songti) : le
        // pipeline ne doit pas paniquer même si la résolution Unicode via
        // `/Encoding` (pensée pour WinAnsi/StandardEncoding) ne couvre pas
        // ces codes — voir STATUS.md pour la limite documentée (glyphes
        // dessinés via le contour, mais 0 caractère Unicode récupéré).
        let bytes = include_bytes!("../tests/fixtures/cjk_text.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        assert_eq!(doc.page_count().unwrap(), 1);
    }

    #[test]
    fn opens_large_multipage_pdf() {
        let bytes = include_bytes!("../tests/fixtures/large_60_pages.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        assert_eq!(doc.page_count().unwrap(), 60);
        let last_page = doc.page(59).unwrap();
        assert_eq!(last_page.media_box, [0.0, 0.0, 612.0, 792.0]);
    }
}
