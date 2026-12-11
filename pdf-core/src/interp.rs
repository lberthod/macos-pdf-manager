//! Interpréteur de flux de contenu — architecture.md §4.5. Consomme les
//! instructions produites par `content::parse_content_stream` et maintient
//! un état graphique (pile `q`/`Q`, CTM, état texte) pour produire une
//! `DisplayList`.
//!
//! Limitations connues à ce stade — voir sprint.md :
//! - Polices composites (`/Type0`) : gérées (`show_text` branche sur
//!   `Font::is_composite()`, codes 2 octets = CID via `Font::decode_composite`)
//!   mais seulement pour l'`/Encoding` `Identity-H`/`Identity-V` — voir la
//!   doc de module de `font.rs` pour le périmètre exact et ce qui retombe en
//!   best-effort plutôt que d'être rejeté.
//! - Le clip (`W`/`W*`) est suivi dans l'état graphique (intersection des
//!   clips imbriqués, sauvegardé/restauré par `q`/`Q`) et propagé à chaque
//!   `DisplayItem` émis ensuite ; son application effective au rendu se
//!   trouve dans `pdf-render`.
//! - Modes de rendu du texte (`Tr`, ISO 32000-1 §9.3.6) : portés par chaque
//!   `DisplayItem::Glyph` (`render_mode`) ; les glyphes sont toujours émis,
//!   même invisibles (`Tr 3`/`Tr 7`), pour rester extractibles. Les modes 4
//!   à 7 accumulent le contour des glyphes (espace page) pendant le `BT`/`ET`
//!   et l'ajoutent au clip courant au `ET` (voir `finish_text_clip`).
//!   Approximation : un glyphe sans contour disponible (police non intégrée
//!   sans substitution, Type1 historique) n'ajoute rien au clip ; si aucun
//!   glyphe n'en a, le clip texte est ignoré plutôt que de tout masquer.
//! - Pointillés (`d`, ou `/D` d'un `ExtGState`) : normalisés par
//!   `DashPattern::new`, mis à l'échelle de la CTM à la peinture et portés
//!   par `DisplayItem::Path::dash`. Les contours de texte (`Tr 1`/`2`/`5`/`6`)
//!   restent tracés pleins.
//! - Les patterns, shadings et le contenu marqué sont ignorés.
//! - Les images XObject ne sont pas décodées (position seulement).

use std::collections::BTreeMap;
use std::rc::Rc;

use crate::content::{parse_content_stream, ContentInstruction};
use crate::display::{
    ClipPath, ClipStack, Color, DashPattern, DecodedImage, DisplayItem, DisplayList, FillRule,
    Matrix, PaintOp, PathSegment, TextRenderMode,
};
use crate::document::Document;
use crate::error::Result;
use crate::font::Font;
use crate::object::{Dictionary, ObjRef, Object, Stream};

const MAX_XOBJECT_DEPTH: usize = 12;

/// Budget cumulé d'invocations de Form XObjects pour une page. Audit
/// 2026-10-26 #13 : `MAX_XOBJECT_DEPTH` borne la *profondeur* (pas de
/// débordement de pile) mais pas le *travail* — un Form qui s'invoque *b*
/// fois par niveau exécute b¹² flux (b = 3 : 265 720 items ; b = 10 :
/// hang/OOM garanti). Une page réelle n'approche pas ce nombre même en
/// réutilisant massivement un symbole (cartographie).
const MAX_FORM_INVOCATIONS_PER_PAGE: usize = 100_000;

/// Budget cumulé d'octets de contenu décodé interprétés à travers les Form
/// XObjects d'une page : la moitié du plus gros flux de contenu unique
/// autorisé (`filters::MAX_DECODED_LEN`, 256 Mo), pour que l'imbrication de
/// Forms n'amplifie pas au-delà de ce qu'un seul flux pourrait déjà faire.
/// Chaque invocation compte la taille de son flux, même si c'est le même
/// Form réinvoqué : c'est le travail d'interprétation qui est borné.
const MAX_FORM_BYTES_PER_PAGE: usize = 128 * 1024 * 1024;

/// Profondeur maximale de la chaîne de clips (`W`/`W*` sans `Q` pour les
/// dépiler). Audit 2026-10-26 #27 : chaque clip recopie la chaîne de ses
/// parents, donc N clips imbriqués coûtaient O(N²) en mémoire et en rendu
/// (chaque item rejoue toute la chaîne). Au-delà, un nouveau clip est
/// ignoré (le contenu est moins rogné, jamais masqué à tort). Le moteur GPU
/// code en outre chaque niveau dans un stencil 8 bits : la limite reste
/// loin de 255. Les PDF réels imbriquent rarement plus de quelques dizaines
/// de clips.
const MAX_CLIP_DEPTH: usize = 64;

/// Total d'octets RGBA d'images *distinctes* qu'une page s'autorise à
/// décoder. Audit 2026-10-26 #28 : chaque image distincte peut atteindre
/// 64 M pixels (256 Mo RGBA, plafond de `image.rs`), et quelques images
/// compressées de quelques Ko chacune suffisaient à réclamer plusieurs Go.
/// Une page scannée réelle (A4 couleur à 600 dpi) fait ~140 Mo RGBA. Les
/// images au-delà du budget ne sont pas peintes (`pixels: None`).
const MAX_PAGE_IMAGE_BYTES: u64 = 512 * 1024 * 1024;

/// Nombre maximal de segments de contour accumulés dans le clip d'un objet
/// texte (`Tr` 4 à 7). Une page de texte dense en mode clip (quelques
/// milliers de glyphes de quelques dizaines de segments) reste loin en
/// dessous ; au-delà (flux hostile), le clip texte de ce `BT`/`ET` est
/// abandonné — le contenu est moins rogné, jamais masqué à tort, comme pour
/// `MAX_CLIP_DEPTH`.
const MAX_TEXT_CLIP_SEGMENTS: usize = 500_000;

#[derive(Debug, Clone)]
struct GraphicsState {
    ctm: Matrix,
    fill_color: Color,
    stroke_color: Color,
    fill_alpha: f64,
    stroke_alpha: f64,
    line_width: f64,
    char_spacing: f64,
    word_spacing: f64,
    h_scale: f64,
    leading: f64,
    font: Option<String>,
    font_size: f64,
    text_rise: f64,
    /// Mode de rendu du texte (`Tr`), partie de l'état texte donc sauvegardé
    /// par `q`/`Q` (ISO 32000-1 §9.3.1).
    text_render_mode: TextRenderMode,
    /// Motif de pointillés courant (`d`), en espace utilisateur ; `None` =
    /// trait plein.
    dash: Option<DashPattern>,
    /// Chaîne de clips actifs (intersection) — `None` = pas de clip. Fait
    /// partie de l'état graphique : sauvegardé/restauré par `q`/`Q` comme le
    /// reste de `GraphicsState`.
    clip: Option<ClipStack>,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            ctm: Matrix::IDENTITY,
            fill_color: Color::default(),
            stroke_color: Color::default(),
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            line_width: 1.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            h_scale: 1.0,
            leading: 0.0,
            font: None,
            font_size: 0.0,
            text_rise: 0.0,
            text_render_mode: TextRenderMode::Fill,
            dash: None,
            clip: None,
        }
    }
}

/// Avance de repli quand aucune police n'est résolvable dans les ressources
/// (référence manquante, police composite `/Type0` non supportée...) — dans
/// le cas courant d'une police simple résolue, `font::Font::decode_simple`
/// fournit une largeur réelle (`/Widths` ou table Helvetica AFM).
const PLACEHOLDER_GLYPH_WIDTH_PER_MILLE: f64 = 500.0;

pub struct Interpreter<'a> {
    doc: &'a Document,
    display: DisplayList,
    gs: GraphicsState,
    gs_stack: Vec<GraphicsState>,
    current_path: Vec<PathSegment>,
    current_point: (f64, f64),
    subpath_start: (f64, f64),
    pending_clip: Option<FillRule>,
    text_matrix: Matrix,
    text_line_matrix: Matrix,
    /// Contours (espace page) des glyphes montrés en mode clip (`Tr` 4 à 7)
    /// dans l'objet texte courant, ajoutés au clip au `ET`.
    text_clip: Vec<PathSegment>,
    /// `MAX_TEXT_CLIP_SEGMENTS` dépassé dans l'objet texte courant.
    text_clip_overflow: bool,
    resources_stack: Vec<Dictionary>,
    depth: usize,
    /// Cache des polices déjà chargées (`Font::load`), clé par référence
    /// d'objet indirect (Sprint 57, "Optimisation performance sur gros
    /// fichiers" — sprint.md) : `show_text` rechargeait sinon le dictionnaire
    /// de police complet (`/Widths`, `/Encoding`, `/ToUnicode`...) à **chaque**
    /// `Tj`/`TJ`, un coût négligeable sur un document modeste mais qui domine
    /// sur un document texte de plusieurs centaines de pages (mesuré :
    /// ~2 ms/page sur un document de 1500 pages/40 lignes, `pdf-cli bench`).
    /// Ne cache que les polices référencées indirectement (le cas normal —
    /// tout générateur PDF réel partage le même objet `/Font` entre les
    /// pages) ; un dictionnaire de police inline (rare) reste rechargé à
    /// chaque appel, comme avant — aucun risque de partage incorrect entre
    /// `resources_stack` imbriquées puisqu'il n'y a alors pas de référence
    /// d'objet stable à utiliser comme clé.
    font_cache: BTreeMap<ObjRef, Rc<Font>>,
    /// Images déjà décodées, clé par référence d'objet (un flux d'image est
    /// toujours un objet indirect) — même principe que `font_cache`. Un
    /// échec de décodage est aussi mémorisé (`None`) : redécoder 1000 fois
    /// une image JBIG2 non supportée n'apporterait rien. Voir
    /// `MAX_PAGE_IMAGE_BYTES` (audit 2026-10-26 #28).
    image_cache: BTreeMap<ObjRef, Option<Rc<DecodedImage>>>,
    /// Octets RGBA restants avant d'atteindre `MAX_PAGE_IMAGE_BYTES`.
    image_bytes_left: u64,
    /// Invocations de Form XObjects restantes (`MAX_FORM_INVOCATIONS_PER_PAGE`).
    form_invocations_left: usize,
    /// Octets de contenu de Forms restants (`MAX_FORM_BYTES_PER_PAGE`).
    form_bytes_left: usize,
}

impl<'a> Interpreter<'a> {
    pub fn new(doc: &'a Document, resources: Dictionary) -> Self {
        Self {
            doc,
            display: DisplayList::new(),
            gs: GraphicsState::default(),
            gs_stack: Vec::new(),
            current_path: Vec::new(),
            current_point: (0.0, 0.0),
            subpath_start: (0.0, 0.0),
            pending_clip: None,
            text_matrix: Matrix::IDENTITY,
            text_line_matrix: Matrix::IDENTITY,
            text_clip: Vec::new(),
            text_clip_overflow: false,
            resources_stack: vec![resources],
            depth: 0,
            font_cache: BTreeMap::new(),
            image_cache: BTreeMap::new(),
            image_bytes_left: MAX_PAGE_IMAGE_BYTES,
            form_invocations_left: MAX_FORM_INVOCATIONS_PER_PAGE,
            form_bytes_left: MAX_FORM_BYTES_PER_PAGE,
        }
    }

    /// Interprète le contenu d'une page entière et retourne la display list.
    pub fn run_page(
        doc: &'a Document,
        resources: Dictionary,
        content: &[u8],
    ) -> Result<DisplayList> {
        let mut interp = Self::new(doc, resources);
        interp.run(content)?;
        Ok(interp.display)
    }

    /// Comme `run_page`, en ajoutant ensuite le rendu des apparences
    /// d'annotations (`/Annots`, Sprint 13-14) — surlignages, notes,
    /// champs de formulaire remplis, etc., chacun via son flux `/AP /N`.
    /// Variante à part plutôt que fusionnée dans `run_page` : la plupart des
    /// appelants existants (tests, `pdf-cli render-info`) n'ont pas besoin
    /// de résoudre `/Annots` et passent directement des ressources sans le
    /// dictionnaire de page complet.
    pub fn run_page_with_annotations(
        doc: &'a Document,
        page: &crate::page::Page,
        content: &[u8],
    ) -> Result<DisplayList> {
        let mut interp = Self::new(doc, page.resources.clone());
        interp.run(content)?;
        interp.append_annotations(page)?;
        Ok(interp.display)
    }

    /// Rend chaque annotation visible de `page.dict /Annots` via son flux
    /// d'apparence normale (`/AP /N`, ISO 32000-1 §12.5.5) : transforme le
    /// `/BBox` de l'apparence par sa `/Matrix`, calcule la boîte englobante
    /// du résultat, puis la matrice qui fait correspondre cette boîte au
    /// `/Rect` de l'annotation dans l'espace page — exactement l'algorithme
    /// que suivrait un lecteur PDF conforme, pas une approximation. Ignore
    /// silencieusement toute annotation sans apparence exploitable
    /// (`/AP` absent, `/BBox` absent, dimensions dégénérées) plutôt que
    /// d'échouer toute la page : une annotation mal formée ne doit jamais
    /// empêcher le reste de s'afficher.
    fn append_annotations(&mut self, page: &crate::page::Page) -> Result<()> {
        let Some(annots_obj) = page.dict.get("Annots") else {
            return Ok(());
        };
        let annots = self.doc.get(annots_obj)?;
        let Some(annot_refs) = annots.as_array() else {
            return Ok(());
        };

        for annot_ref in annot_refs {
            let Ok(annot_obj) = self.doc.get(annot_ref) else {
                continue;
            };
            let Some(annot_dict) = annot_obj.as_dict() else {
                continue;
            };

            // Bits `Hidden` (2) et `NoView` (6), ISO 32000-1 §12.5.3 tableau 165.
            if let Some(flags) = annot_dict.get("F").and_then(|o| o.as_int()) {
                if flags & 0x2 != 0 || flags & 0x20 != 0 {
                    continue;
                }
            }

            let Some(rect) = annot_dict
                .get("Rect")
                .and_then(|o| o.as_array())
                .filter(|r| r.len() >= 4)
            else {
                continue;
            };
            let rect = [
                obj_num(&rect[0]),
                obj_num(&rect[1]),
                obj_num(&rect[2]),
                obj_num(&rect[3]),
            ];

            let Some(stream) = self.resolve_normal_appearance(annot_dict)? else {
                continue;
            };

            let Some(bbox) = stream
                .dict
                .get("BBox")
                .and_then(|o| o.as_array())
                .filter(|b| b.len() >= 4)
            else {
                continue;
            };
            let bbox = [
                obj_num(&bbox[0]),
                obj_num(&bbox[1]),
                obj_num(&bbox[2]),
                obj_num(&bbox[3]),
            ];
            let matrix = stream
                .dict
                .get("Matrix")
                .and_then(|o| o.as_array())
                .and_then(matrix_from)
                .unwrap_or(Matrix::IDENTITY);

            let corners = [
                (bbox[0], bbox[1]),
                (bbox[2], bbox[1]),
                (bbox[2], bbox[3]),
                (bbox[0], bbox[3]),
            ];
            let transformed: Vec<(f64, f64)> =
                corners.iter().map(|&(x, y)| matrix.apply(x, y)).collect();
            let min_x = transformed
                .iter()
                .map(|p| p.0)
                .fold(f64::INFINITY, f64::min);
            let max_x = transformed
                .iter()
                .map(|p| p.0)
                .fold(f64::NEG_INFINITY, f64::max);
            let min_y = transformed
                .iter()
                .map(|p| p.1)
                .fold(f64::INFINITY, f64::min);
            let max_y = transformed
                .iter()
                .map(|p| p.1)
                .fold(f64::NEG_INFINITY, f64::max);

            let bbox_w = (max_x - min_x).max(1e-6);
            let bbox_h = (max_y - min_y).max(1e-6);
            let rect_x0 = rect[0].min(rect[2]);
            let rect_y0 = rect[1].min(rect[3]);
            let rect_w = (rect[2] - rect[0]).abs().max(1e-6);
            let rect_h = (rect[3] - rect[1]).abs().max(1e-6);

            // Boîte transformée -> espace page : translation à l'origine,
            // mise à l'échelle boîte -> Rect, puis translation au coin du Rect.
            let fit = Matrix::translation(-min_x, -min_y)
                .then(&Matrix::new(
                    rect_w / bbox_w,
                    0.0,
                    0.0,
                    rect_h / bbox_h,
                    0.0,
                    0.0,
                ))
                .then(&Matrix::translation(rect_x0, rect_y0));
            let final_matrix = matrix.then(&fit);

            let Ok(decoded) = crate::filters::decode_stream(&stream) else {
                continue;
            };
            let form_resources = match stream.dict.get("Resources") {
                Some(obj) => self
                    .doc
                    .get(obj)?
                    .as_dict()
                    .cloned()
                    .unwrap_or_else(Dictionary::new),
                None => self.resources_stack.first().cloned().unwrap_or_default(),
            };

            let saved_gs = self.gs.clone();
            self.gs = GraphicsState {
                ctm: final_matrix,
                ..GraphicsState::default()
            };
            self.resources_stack.push(form_resources);
            self.depth += 1;
            let _ = self.run(&decoded);
            self.depth -= 1;
            self.resources_stack.pop();
            self.gs = saved_gs;
        }
        Ok(())
    }

    /// Résout `/AP /N` d'une annotation en un flux directement utilisable :
    /// soit un flux unique, soit un dictionnaire d'états indexé par `/AS`
    /// (ex. cases à cocher, boutons radio) dont on ne prend que l'état actif.
    fn resolve_normal_appearance(
        &self,
        annot_dict: &Dictionary,
    ) -> Result<Option<crate::object::Stream>> {
        let Some(ap_obj) = annot_dict.get("AP") else {
            return Ok(None);
        };
        let Some(ap_dict) = self.doc.get(ap_obj)?.as_dict().cloned() else {
            return Ok(None);
        };
        let Some(n_obj) = ap_dict.get("N") else {
            return Ok(None);
        };
        match self.doc.get(n_obj)? {
            Object::Stream(s) => Ok(Some(s)),
            Object::Dictionary(states) => {
                let Some(state_name) = annot_dict.get("AS").and_then(|o| o.as_name()) else {
                    return Ok(None);
                };
                let Some(state_obj) = states.get(state_name) else {
                    return Ok(None);
                };
                match self.doc.get(state_obj)? {
                    Object::Stream(s) => Ok(Some(s)),
                    _ => Ok(None),
                }
            }
            _ => Ok(None),
        }
    }

    fn run(&mut self, content: &[u8]) -> Result<()> {
        let instructions = parse_content_stream(content)?;
        for instr in instructions {
            self.exec(&instr)?;
        }
        Ok(())
    }

    fn exec(&mut self, instr: &ContentInstruction) -> Result<()> {
        let ops = &instr.operands;
        match instr.operator.as_str() {
            "q" => self.gs_stack.push(self.gs.clone()),
            "Q" => {
                if let Some(gs) = self.gs_stack.pop() {
                    self.gs = gs;
                }
            }
            "cm" => {
                if let Some(m) = matrix_from(ops) {
                    self.gs.ctm = m.then(&self.gs.ctm);
                }
            }
            "w" => self.gs.line_width = num(ops, 0),
            "d" => {
                self.gs.dash = match (ops.first(), ops.get(1)) {
                    (Some(Object::Array(array)), phase) => {
                        dash_from(array, phase.map_or(0.0, obj_num))
                    }
                    _ => None,
                };
            }

            // Construction de chemin.
            "m" => {
                let p = (num(ops, 0), num(ops, 1));
                self.current_point = p;
                self.subpath_start = p;
                self.current_path.push(PathSegment::MoveTo(self.tp(p)));
            }
            "l" => {
                let p = (num(ops, 0), num(ops, 1));
                self.current_point = p;
                self.current_path.push(PathSegment::LineTo(self.tp(p)));
            }
            "c" => {
                let c1 = (num(ops, 0), num(ops, 1));
                let c2 = (num(ops, 2), num(ops, 3));
                let to = (num(ops, 4), num(ops, 5));
                self.current_path.push(PathSegment::CurveTo {
                    c1: self.tp(c1),
                    c2: self.tp(c2),
                    to: self.tp(to),
                });
                self.current_point = to;
            }
            "v" => {
                let c1 = self.current_point;
                let c2 = (num(ops, 0), num(ops, 1));
                let to = (num(ops, 2), num(ops, 3));
                self.current_path.push(PathSegment::CurveTo {
                    c1: self.tp(c1),
                    c2: self.tp(c2),
                    to: self.tp(to),
                });
                self.current_point = to;
            }
            "y" => {
                let c1 = (num(ops, 0), num(ops, 1));
                let to = (num(ops, 2), num(ops, 3));
                self.current_path.push(PathSegment::CurveTo {
                    c1: self.tp(c1),
                    c2: self.tp(to),
                    to: self.tp(to),
                });
                self.current_point = to;
            }
            "h" => {
                self.current_path.push(PathSegment::ClosePath);
                self.current_point = self.subpath_start;
            }
            "re" => {
                let (x, y, w, h) = (num(ops, 0), num(ops, 1), num(ops, 2), num(ops, 3));
                self.current_path.push(PathSegment::MoveTo(self.tp((x, y))));
                self.current_path
                    .push(PathSegment::LineTo(self.tp((x + w, y))));
                self.current_path
                    .push(PathSegment::LineTo(self.tp((x + w, y + h))));
                self.current_path
                    .push(PathSegment::LineTo(self.tp((x, y + h))));
                self.current_path.push(PathSegment::ClosePath);
                self.current_point = (x, y);
                self.subpath_start = (x, y);
            }

            // Clip : la sémantique PDF (ISO 32000-1 §8.5.4) veut que le
            // nouveau clip prenne effet seulement après le prochain
            // opérateur de peinture (souvent `n`, qui ne peint rien).
            "W" => self.pending_clip = Some(FillRule::NonZero),
            "W*" => self.pending_clip = Some(FillRule::EvenOdd),

            // Peinture de chemin.
            "S" => self.paint_path(PaintOp::Stroke, FillRule::NonZero),
            "s" => {
                self.current_path.push(PathSegment::ClosePath);
                self.paint_path(PaintOp::Stroke, FillRule::NonZero);
            }
            "f" | "F" => self.paint_path(PaintOp::Fill, FillRule::NonZero),
            "f*" => self.paint_path(PaintOp::Fill, FillRule::EvenOdd),
            "B" => self.paint_path(PaintOp::FillStroke, FillRule::NonZero),
            "B*" => self.paint_path(PaintOp::FillStroke, FillRule::EvenOdd),
            "b" => {
                self.current_path.push(PathSegment::ClosePath);
                self.paint_path(PaintOp::FillStroke, FillRule::NonZero);
            }
            "b*" => {
                self.current_path.push(PathSegment::ClosePath);
                self.paint_path(PaintOp::FillStroke, FillRule::EvenOdd);
            }
            "n" => self.paint_path(PaintOp::None, FillRule::NonZero),

            // Couleur.
            "g" => self.gs.fill_color = Color::Gray(num(ops, 0)),
            "G" => self.gs.stroke_color = Color::Gray(num(ops, 0)),
            "rg" => self.gs.fill_color = Color::Rgb(num(ops, 0), num(ops, 1), num(ops, 2)),
            "RG" => self.gs.stroke_color = Color::Rgb(num(ops, 0), num(ops, 1), num(ops, 2)),
            "k" => {
                self.gs.fill_color = Color::Cmyk(num(ops, 0), num(ops, 1), num(ops, 2), num(ops, 3))
            }
            "K" => {
                self.gs.stroke_color =
                    Color::Cmyk(num(ops, 0), num(ops, 1), num(ops, 2), num(ops, 3))
            }
            "sc" | "scn" => {
                if let Some(c) = color_from_components(ops) {
                    self.gs.fill_color = c;
                }
            }
            "SC" | "SCN" => {
                if let Some(c) = color_from_components(ops) {
                    self.gs.stroke_color = c;
                }
            }

            // État graphique étendu (partiel : /LW seulement pour l'instant).
            "gs" => self.apply_ext_gstate(ops)?,

            // Texte.
            "BT" => {
                self.text_matrix = Matrix::IDENTITY;
                self.text_line_matrix = Matrix::IDENTITY;
                self.text_clip.clear();
                self.text_clip_overflow = false;
            }
            "ET" => self.finish_text_clip(),
            "Tf" => {
                if let Some(Object::Name(name)) = ops.first() {
                    self.gs.font = Some(name.clone());
                }
                self.gs.font_size = num(ops, 1);
            }
            "Tc" => self.gs.char_spacing = num(ops, 0),
            "Tw" => self.gs.word_spacing = num(ops, 0),
            "Tz" => self.gs.h_scale = num(ops, 0) / 100.0,
            "TL" => self.gs.leading = num(ops, 0),
            "Ts" => self.gs.text_rise = num(ops, 0),
            "Tr" => {
                // Un réel entier (`3.0 Tr`) est toléré ; tout le reste
                // (non numérique, hors 0..=7) laisse le mode courant.
                let mode = match ops.first() {
                    Some(Object::Integer(n)) => TextRenderMode::from_operand(*n),
                    Some(Object::Real(f)) if f.fract() == 0.0 && f.abs() < 8.5 => {
                        TextRenderMode::from_operand(*f as i64)
                    }
                    _ => None,
                };
                if let Some(mode) = mode {
                    self.gs.text_render_mode = mode;
                }
            }
            "Td" => {
                let m = Matrix::translation(num(ops, 0), num(ops, 1)).then(&self.text_line_matrix);
                self.text_line_matrix = m;
                self.text_matrix = m;
            }
            "TD" => {
                self.gs.leading = -num(ops, 1);
                let m = Matrix::translation(num(ops, 0), num(ops, 1)).then(&self.text_line_matrix);
                self.text_line_matrix = m;
                self.text_matrix = m;
            }
            "Tm" => {
                let m = matrix_from(ops).unwrap_or(Matrix::IDENTITY);
                self.text_line_matrix = m;
                self.text_matrix = m;
            }
            "T*" => {
                let m = Matrix::translation(0.0, -self.gs.leading).then(&self.text_line_matrix);
                self.text_line_matrix = m;
                self.text_matrix = m;
            }
            "Tj" => {
                if let Some(Object::String(s)) = ops.first() {
                    self.show_text(s);
                }
            }
            "'" => {
                let m = Matrix::translation(0.0, -self.gs.leading).then(&self.text_line_matrix);
                self.text_line_matrix = m;
                self.text_matrix = m;
                if let Some(Object::String(s)) = ops.first() {
                    self.show_text(s);
                }
            }
            "\"" => {
                self.gs.word_spacing = num(ops, 0);
                self.gs.char_spacing = num(ops, 1);
                let m = Matrix::translation(0.0, -self.gs.leading).then(&self.text_line_matrix);
                self.text_line_matrix = m;
                self.text_matrix = m;
                if let Some(Object::String(s)) = ops.get(2) {
                    self.show_text(s);
                }
            }
            "TJ" => {
                if let Some(Object::Array(items)) = ops.first() {
                    for item in items {
                        match item {
                            Object::String(s) => self.show_text(s),
                            other => {
                                if let Some(adj) =
                                    other.as_int().map(|n| n as f64).or(match other {
                                        Object::Real(f) => Some(*f),
                                        _ => None,
                                    })
                                {
                                    let dx = -adj / 1000.0 * self.gs.font_size * self.gs.h_scale;
                                    self.text_matrix =
                                        Matrix::translation(dx, 0.0).then(&self.text_matrix);
                                }
                            }
                        }
                    }
                }
            }

            "Do" => self.do_xobject(ops)?,

            // Contenu marqué, groupes de compatibilité, autres paramètres
            // d'état graphique (J, j, M, ri, i) : ignorés à ce stade.
            _ => {}
        }
        Ok(())
    }

    fn tp(&self, (x, y): (f64, f64)) -> (f64, f64) {
        self.gs.ctm.apply(x, y)
    }

    fn paint_path(&mut self, paint: PaintOp, fill_rule: FillRule) {
        let clip_rule = self.pending_clip;
        let sets_clip = clip_rule.is_some();
        if (paint != PaintOp::None || sets_clip) && !self.current_path.is_empty() {
            let segments = std::mem::take(&mut self.current_path);
            // Le nouveau clip (s'il y en a un) doit intersecter les clips déjà
            // actifs, mais ne s'applique qu'aux items *suivants* — celui-ci
            // est donc peint avec le clip *avant* mise à jour.
            let clip_before = self.gs.clip.clone();
            if let Some(rule) = clip_rule {
                let depth = self.gs.clip.as_deref().map_or(0, Vec::len);
                // Au-delà de `MAX_CLIP_DEPTH`, le nouveau clip est ignoré
                // (voir la constante). Le clonage de la chaîne parente ne
                // copie que des pointeurs (`ClipPath::segments` est un
                // `Rc<[_]>`), donc il reste O(profondeur).
                if depth < MAX_CLIP_DEPTH {
                    let mut stack: Vec<ClipPath> =
                        self.gs.clip.as_deref().cloned().unwrap_or_default();
                    stack.push(ClipPath {
                        segments: Rc::from(segments.as_slice()),
                        fill_rule: rule,
                    });
                    self.gs.clip = Some(Rc::new(stack));
                }
            }
            let dash = if matches!(paint, PaintOp::Stroke | PaintOp::FillStroke) {
                self.dash_in_page_space()
            } else {
                None
            };
            self.display.items.push(DisplayItem::Path {
                segments,
                paint,
                fill_rule,
                fill_color: self.gs.fill_color,
                stroke_color: self.gs.stroke_color,
                fill_alpha: self.gs.fill_alpha,
                stroke_alpha: self.gs.stroke_alpha,
                dash,
                line_width: self.gs.line_width,
                sets_clip,
                clip: clip_before,
            });
        }
        self.current_path.clear();
        self.pending_clip = None;
    }

    /// Motif de pointillés courant ramené en espace page : les longueurs de
    /// `d` sont en espace utilisateur (ISO 32000-1 §8.4.3.6), alors que les
    /// segments émis sont déjà transformés par la CTM. Mise à l'échelle par
    /// le facteur d'échelle moyen de la CTM (`sqrt(|det|)`), exact pour une
    /// CTM sans étirement anisotrope.
    fn dash_in_page_space(&self) -> Option<DashPattern> {
        let dash = self.gs.dash.as_ref()?;
        let m = &self.gs.ctm;
        let factor = (m.a * m.d - m.b * m.c).abs().sqrt();
        if factor == 1.0 {
            Some(dash.clone())
        } else {
            dash.scaled(factor)
        }
    }

    /// `ET` : ajoute au clip courant l'union des contours accumulés par les
    /// glyphes montrés en mode clip (`Tr` 4 à 7) — ISO 32000-1 §9.3.6, le
    /// clip texte ne s'applique qu'après la fin de l'objet texte, et dure
    /// jusqu'au `Q` qui restaure l'état graphique.
    fn finish_text_clip(&mut self) {
        let segments = std::mem::take(&mut self.text_clip);
        let overflow = std::mem::replace(&mut self.text_clip_overflow, false);
        if segments.is_empty() || overflow {
            return;
        }
        let depth = self.gs.clip.as_deref().map_or(0, Vec::len);
        if depth >= MAX_CLIP_DEPTH {
            return;
        }
        let mut stack: Vec<ClipPath> = self.gs.clip.as_deref().cloned().unwrap_or_default();
        stack.push(ClipPath {
            segments: Rc::from(segments),
            fill_rule: FillRule::NonZero,
        });
        self.gs.clip = Some(Rc::new(stack));
    }

    fn show_text(&mut self, bytes: &[u8]) {
        let font_name = self.gs.font.clone().unwrap_or_default();
        let font = self.lookup_font(&font_name);

        match &font {
            // Police composite (`/Type0`) : codes 2 octets = CID (voir
            // `Font::decode_composite` pour le périmètre exact,
            // Identity-H/V). L'espacement de mot (`Tw`) ne s'applique qu'au
            // code 1 octet 32 (ISO 32000-1 §9.3.3) : jamais le cas ici.
            Some(f) if f.is_composite() => {
                for cid in f.decode_composite(bytes) {
                    let (unicode, width_per_mille) = f.cid_metrics(cid);
                    let outline = f.cid_glyph_outline(cid);
                    self.emit_glyph(
                        &font_name,
                        cid,
                        unicode,
                        width_per_mille,
                        false,
                        outline,
                        false,
                    );
                }
            }
            Some(f) => {
                for &code in bytes {
                    let (unicode, width_per_mille) = f.decode_simple(code);
                    let outline = f.glyph_outline(code, unicode);
                    self.emit_glyph(
                        &font_name,
                        code as u32,
                        unicode,
                        width_per_mille,
                        false,
                        outline,
                        code == b' ',
                    );
                }
            }
            None => {
                for &code in bytes {
                    self.emit_glyph(
                        &font_name,
                        code as u32,
                        None,
                        PLACEHOLDER_GLYPH_WIDTH_PER_MILLE,
                        true,
                        None,
                        code == b' ',
                    );
                }
            }
        }
    }

    /// Émet un `DisplayItem::Glyph` pour un code/CID déjà résolu en
    /// `(unicode, largeur)` et avance `text_matrix` en conséquence — partagé
    /// entre les trois chemins de `show_text` (police simple, composite,
    /// non résolue) pour ne pas dupliquer le calcul de transform/avance.
    #[allow(clippy::too_many_arguments)]
    fn emit_glyph(
        &mut self,
        font_name: &str,
        code: u32,
        unicode: Option<char>,
        width_per_mille: f64,
        advance_is_estimated: bool,
        outline: Option<Vec<PathSegment>>,
        apply_word_spacing: bool,
    ) {
        let scale = Matrix::new(
            self.gs.font_size * self.gs.h_scale,
            0.0,
            0.0,
            self.gs.font_size,
            0.0,
            self.gs.text_rise,
        );
        let transform = scale.then(&self.text_matrix).then(&self.gs.ctm);
        let render_mode = self.gs.text_render_mode;

        if render_mode.clips() && !self.text_clip_overflow {
            if let Some(outline) = &outline {
                if self.text_clip.len() + outline.len() > MAX_TEXT_CLIP_SEGMENTS {
                    self.text_clip_overflow = true;
                    self.text_clip = Vec::new();
                } else {
                    self.text_clip
                        .extend(outline.iter().map(|seg| seg.transformed(&transform)));
                }
            }
        }

        self.display.items.push(DisplayItem::Glyph {
            font: font_name.to_string(),
            code,
            unicode,
            transform,
            color: self.gs.fill_color,
            advance_is_estimated,
            outline,
            clip: self.gs.clip.clone(),
            render_mode,
            stroke_color: self.gs.stroke_color,
            line_width: self.gs.line_width,
        });

        let word_spacing = if apply_word_spacing {
            self.gs.word_spacing
        } else {
            0.0
        };
        let advance =
            (width_per_mille / 1000.0 * self.gs.font_size + self.gs.char_spacing + word_spacing)
                * self.gs.h_scale;
        self.text_matrix = Matrix::translation(advance, 0.0).then(&self.text_matrix);
    }

    fn apply_ext_gstate(&mut self, ops: &[Object]) -> Result<()> {
        let Some(Object::Name(name)) = ops.first() else {
            return Ok(());
        };
        let Some(ext_gstate) = self.lookup_resource("ExtGState", name)? else {
            return Ok(());
        };
        let as_f64 = |o: &Object| match o {
            Object::Integer(n) => Some(*n as f64),
            Object::Real(f) => Some(*f),
            _ => None,
        };
        if let Some(dict) = ext_gstate.as_dict() {
            if let Some(lw) = dict.get("LW").and_then(|o| o.as_int()) {
                self.gs.line_width = lw as f64;
            }
            if let Some(ca) = dict.get("ca").and_then(as_f64) {
                self.gs.fill_alpha = ca.clamp(0.0, 1.0);
            }
            if let Some(ca_stroke) = dict.get("CA").and_then(as_f64) {
                self.gs.stroke_alpha = ca_stroke.clamp(0.0, 1.0);
            }
            // `/D [[tableau] phase]` (ISO 32000-1 §8.4.5, tableau 58).
            if let Some(d) = dict.get("D").and_then(|o| o.as_array()) {
                if let (Some(Object::Array(array)), phase) = (d.first(), d.get(1)) {
                    self.gs.dash = dash_from(array, phase.map_or(0.0, obj_num));
                }
            }
        }
        Ok(())
    }

    fn do_xobject(&mut self, ops: &[Object]) -> Result<()> {
        let Some(Object::Name(name)) = ops.first() else {
            return Ok(());
        };
        let Some(xobj) = self.lookup_resource("XObject", name)? else {
            return Ok(());
        };
        let Object::Stream(stream) = &xobj else {
            return Ok(());
        };

        match stream.dict.get("Subtype").and_then(|o| o.as_name()) {
            Some("Image") => {
                // Une image non supportée (CCITT, JBIG2, espace colorimétrique
                // indexé...) ne doit pas faire échouer tout le reste de la
                // page : on dégrade en `pixels: None` (voir image.rs).
                let pixels = self.decode_image_cached(name, stream);
                self.display.items.push(DisplayItem::Image {
                    resource: name.clone(),
                    transform: self.gs.ctm,
                    pixels,
                    clip: self.gs.clip.clone(),
                });
            }
            Some("Form") => {
                if self.depth >= MAX_XOBJECT_DEPTH {
                    return Ok(()); // garde-fou contre les formes auto-référentes.
                }
                // Budget cumulé par page (voir `MAX_FORM_INVOCATIONS_PER_PAGE`
                // et `MAX_FORM_BYTES_PER_PAGE`) : une fois épuisé, les Forms
                // suivants ne sont plus interprétés.
                if self.form_invocations_left == 0 || self.form_bytes_left == 0 {
                    return Ok(());
                }
                self.form_invocations_left -= 1;
                let decoded = crate::filters::decode_stream(stream)?;
                if decoded.len() > self.form_bytes_left {
                    self.form_bytes_left = 0;
                    return Ok(());
                }
                self.form_bytes_left -= decoded.len();
                let form_resources = match stream.dict.get("Resources") {
                    Some(obj) => self
                        .doc
                        .get(obj)?
                        .as_dict()
                        .cloned()
                        .unwrap_or_else(Dictionary::new),
                    None => self.resources_stack.last().cloned().unwrap_or_default(),
                };
                let form_matrix = stream
                    .dict
                    .get("Matrix")
                    .and_then(|o| o.as_array())
                    .and_then(matrix_from)
                    .unwrap_or(Matrix::IDENTITY);

                let saved_gs = self.gs.clone();
                self.gs.ctm = form_matrix.then(&self.gs.ctm);
                self.resources_stack.push(form_resources);
                self.depth += 1;

                self.run(&decoded)?;

                self.depth -= 1;
                self.resources_stack.pop();
                self.gs = saved_gs;
            }
            _ => {}
        }
        Ok(())
    }

    /// Référence d'objet de l'entrée `name` de la catégorie `category` des
    /// ressources courantes, si c'est une référence indirecte.
    fn resource_ref(&self, category: &str, name: &str) -> Option<ObjRef> {
        let resources = self.resources_stack.last()?;
        let cat_obj = resources.get(category)?;
        let cat_dict = self.doc.get(cat_obj).ok()?;
        cat_dict.as_dict()?.get(name)?.as_reference()
    }

    /// Décode l'image XObject `name` (ou la reprend de `image_cache`), dans
    /// la limite de `MAX_PAGE_IMAGE_BYTES` pour la page (audit 2026-10-26
    /// #28). `None` si le décodage échoue ou si le budget est épuisé.
    fn decode_image_cached(&mut self, name: &str, stream: &Stream) -> Option<Rc<DecodedImage>> {
        let key = self.resource_ref("XObject", name);
        if let Some(cached) = key.and_then(|r| self.image_cache.get(&r)) {
            return cached.clone();
        }
        // Estimation d'après `/Width`/`/Height`, *avant* de décoder : on ne
        // veut pas allouer le bitmap pour le jeter ensuite. Une estimation
        // impossible (dimensions absentes ou démesurées) est laissée aux
        // contrôles de `decode_image`, qui rejettent ces cas proprement.
        let over_budget =
            image_rgba_estimate(&stream.dict).is_some_and(|bytes| bytes > self.image_bytes_left);
        let pixels = if over_budget {
            None
        } else {
            crate::image::decode_image(self.doc, stream)
                .ok()
                .map(Rc::new)
        };
        if let Some(image) = &pixels {
            self.image_bytes_left = self
                .image_bytes_left
                .saturating_sub(image.rgba.len() as u64);
        }
        if let Some(r) = key {
            self.image_cache.insert(r, pixels.clone());
        }
        pixels
    }

    fn lookup_resource(&self, category: &str, name: &str) -> Result<Option<Object>> {
        let Some(resources) = self.resources_stack.last() else {
            return Ok(None);
        };
        let Some(cat_obj) = resources.get(category) else {
            return Ok(None);
        };
        let cat_dict = self.doc.get(cat_obj)?;
        let Some(cat_dict) = cat_dict.as_dict() else {
            return Ok(None);
        };
        let Some(entry) = cat_dict.get(name) else {
            return Ok(None);
        };
        Ok(Some(self.doc.get(entry)?))
    }

    /// Résout et charge la police `name` de la catégorie `/Font` des
    /// ressources courantes, en réutilisant `font_cache` quand l'entrée est
    /// une référence indirecte (le cas normal — voir la doc du champ). Une
    /// entrée introuvable ou dont le chargement échoue n'est jamais mise en
    /// cache (retourne `None` sans rien enregistrer), pour ne pas figer un
    /// échec transitoire.
    fn lookup_font(&mut self, name: &str) -> Option<Rc<Font>> {
        let resources = self.resources_stack.last()?;
        let cat_obj = resources.get("Font")?;
        let cat_dict = self.doc.get(cat_obj).ok()?;
        let cat_dict = cat_dict.as_dict()?;
        let entry = cat_dict.get(name)?;

        if let Object::Reference(r) = entry {
            if let Some(font) = self.font_cache.get(r) {
                return Some(Rc::clone(font));
            }
            let dict = self.doc.resolve(*r).ok()?;
            let dict = dict.as_dict()?;
            let font = Rc::new(Font::load(self.doc, dict).ok()?);
            self.font_cache.insert(*r, Rc::clone(&font));
            return Some(font);
        }

        // Dictionnaire de police inline (rare) : pas de référence stable à
        // utiliser comme clé, donc pas de mise en cache — comportement
        // inchangé par rapport à avant cette optimisation.
        let dict = self.doc.get(entry).ok()?;
        let dict = dict.as_dict()?;
        Font::load(self.doc, dict).ok().map(Rc::new)
    }
}

/// Taille RGBA (4 octets par pixel) qu'aurait l'image une fois décodée,
/// d'après son dictionnaire. `None` si `/Width`/`/Height` manquent ou si le
/// produit déborde.
fn image_rgba_estimate(dict: &Dictionary) -> Option<u64> {
    let width = dict.get("Width")?.as_int()?.max(0) as u64;
    let height = dict.get("Height")?.as_int()?.max(0) as u64;
    width.checked_mul(height)?.checked_mul(4)
}

fn num(ops: &[Object], index: usize) -> f64 {
    ops.get(index)
        .map(|o| match o {
            Object::Integer(n) => *n as f64,
            Object::Real(f) => *f,
            _ => 0.0,
        })
        .unwrap_or(0.0)
}

/// Comme `num`, mais pour un `Object` déjà en main plutôt qu'un opérande de
/// flux de contenu (utilisé pour `/Rect`/`/BBox`, qui viennent d'un
/// dictionnaire d'annotation, pas d'une instruction).
fn obj_num(o: &Object) -> f64 {
    match o {
        Object::Integer(n) => *n as f64,
        Object::Real(f) => *f,
        _ => 0.0,
    }
}

/// Motif de pointillés à partir des opérandes de `d` (ou de `/D`). Une entrée
/// non numérique rend le motif invalide (trait plein), comme une valeur
/// négative — voir `DashPattern::new`. Le tableau n'est pas recopié au-delà
/// de `DashPattern::MAX_ENTRIES` entrées.
fn dash_from(array: &[Object], phase: f64) -> Option<DashPattern> {
    if array.len() > DashPattern::MAX_ENTRIES {
        return None;
    }
    let values = array
        .iter()
        .map(|o| match o {
            Object::Integer(n) => Some(*n as f64),
            Object::Real(f) => Some(*f),
            _ => None,
        })
        .collect::<Option<Vec<f64>>>()?;
    DashPattern::new(values, phase)
}

fn matrix_from(ops: &[Object]) -> Option<Matrix> {
    if ops.len() < 6 {
        return None;
    }
    Some(Matrix::new(
        num(ops, 0),
        num(ops, 1),
        num(ops, 2),
        num(ops, 3),
        num(ops, 4),
        num(ops, 5),
    ))
}

/// Interprète les opérandes de `sc`/`scn`/`SC`/`SCN` : les composantes
/// numériques déterminent l'espace colorimétrique implicite par leur nombre
/// (1 = Gray, 3 = Rgb, 4 = Cmyk). Un éventuel nom de motif (`Pattern`) en
/// dernier opérande est ignoré (patterns non supportés — voir sprint.md).
fn color_from_components(ops: &[Object]) -> Option<Color> {
    let numbers: Vec<f64> = ops
        .iter()
        .filter_map(|o| match o {
            Object::Integer(n) => Some(*n as f64),
            Object::Real(f) => Some(*f),
            _ => None,
        })
        .collect();
    match numbers.len() {
        1 => Some(Color::Gray(numbers[0])),
        3 => Some(Color::Rgb(numbers[0], numbers[1], numbers[2])),
        4 => Some(Color::Cmyk(numbers[0], numbers[1], numbers[2], numbers[3])),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;

    fn doc_with_page(content: &str) -> (Document, Dictionary) {
        let content_bytes = content.as_bytes();
        let body = format!(
            "%PDF-1.7\n\
             1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\
             2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n\
             3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << >> /Contents 4 0 R >>\nendobj\n\
             4 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
            content_bytes.len(),
            content
        );
        let mut bytes = body.into_bytes();
        let offset_of = |data: &[u8], needle: &str| -> usize {
            data.windows(needle.len())
                .position(|w| w == needle.as_bytes())
                .unwrap()
        };
        let offsets: Vec<usize> = (1..=4)
            .map(|n| offset_of(&bytes, &format!("{n} 0 obj")))
            .collect();
        let xref_offset = bytes.len();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1);
        for off in &offsets {
            xref.push_str(&format!("{off:010} 00000 n \n"));
        }
        xref.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF",
            offsets.len() + 1,
            xref_offset
        ));
        bytes.extend_from_slice(xref.as_bytes());

        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        (doc, page.resources)
    }

    #[test]
    fn rectangle_fill_produces_path_item() {
        let (doc, resources) = doc_with_page("1 0 0 rg 100 200 50 60 re f");
        let display =
            Interpreter::run_page(&doc, resources, b"1 0 0 rg 100 200 50 60 re f").unwrap();
        assert_eq!(display.items.len(), 1);
        match &display.items[0] {
            DisplayItem::Path {
                segments,
                paint,
                fill_color,
                ..
            } => {
                assert_eq!(*paint, PaintOp::Fill);
                assert_eq!(*fill_color, Color::Rgb(1.0, 0.0, 0.0));
                // re + implicit close = 5 segments (MoveTo,Line,Line,Line,Close).
                assert_eq!(segments.len(), 5);
                assert_eq!(segments[0], PathSegment::MoveTo((100.0, 200.0)));
            }
            other => panic!("expected Path, got {other:?}"),
        }
        let _ = doc; // conserve la Document en vie pour la durée du test.
    }

    #[test]
    fn text_showing_emits_one_glyph_per_byte() {
        let (doc, resources) = doc_with_page("BT /F1 24 Tf 72 720 Td (Hi) Tj ET");
        let display =
            Interpreter::run_page(&doc, resources, b"BT /F1 24 Tf 72 720 Td (Hi) Tj ET").unwrap();
        let glyphs: Vec<&DisplayItem> = display
            .items
            .iter()
            .filter(|i| matches!(i, DisplayItem::Glyph { .. }))
            .collect();
        assert_eq!(glyphs.len(), 2);
        if let DisplayItem::Glyph { font, code, .. } = glyphs[0] {
            assert_eq!(font, "F1");
            assert_eq!(*code, b'H' as u32);
        } else {
            unreachable!();
        }
    }

    /// Symétrique de `text_showing_emits_one_glyph_per_byte`, pour une
    /// police composite (`/Type0`/`Identity-H`) : la chaîne hexadécimale
    /// `<00090041>` doit produire deux glyphes (CID 9 et CID 0x41), pas
    /// quatre (un par octet) — preuve que `show_text` détecte réellement
    /// `Font::is_composite()` et découpe en CIDs 2 octets plutôt que de
    /// retomber sur l'itération par octet du chemin police simple/placeholder.
    #[test]
    fn text_showing_on_a_composite_font_emits_one_glyph_per_two_byte_cid() {
        let content = "BT /F1 24 Tf 72 720 Td <00090041> Tj ET";
        let body = format!(
            "%PDF-1.7\n\
             1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\
             2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n\
             3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>\nendobj\n\
             4 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n\
             5 0 obj\n<< /Type /Font /Subtype /Type0 /Encoding /Identity-H \
             /DescendantFonts [6 0 R] >>\nendobj\n\
             6 0 obj\n<< /Type /Font /Subtype /CIDFontType2 /DW 1000 /W [9 [600]] >>\nendobj\n",
            content.len(),
            content
        );
        let mut bytes = body.into_bytes();
        let offset_of = |data: &[u8], needle: &str| -> usize {
            data.windows(needle.len())
                .position(|w| w == needle.as_bytes())
                .unwrap()
        };
        let offsets: Vec<usize> = (1..=6)
            .map(|n| offset_of(&bytes, &format!("{n} 0 obj")))
            .collect();
        let xref_offset = bytes.len();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1);
        for off in &offsets {
            xref.push_str(&format!("{off:010} 00000 n \n"));
        }
        xref.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF",
            offsets.len() + 1,
            xref_offset
        ));
        bytes.extend_from_slice(xref.as_bytes());

        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        let display = Interpreter::run_page(&doc, page.resources, content.as_bytes()).unwrap();

        let glyphs: Vec<&DisplayItem> = display
            .items
            .iter()
            .filter(|i| matches!(i, DisplayItem::Glyph { .. }))
            .collect();
        assert_eq!(
            glyphs.len(),
            2,
            "expected 2 glyphs (one per CID), not one per byte"
        );

        let DisplayItem::Glyph {
            code: first_code, ..
        } = glyphs[0]
        else {
            unreachable!()
        };
        let DisplayItem::Glyph {
            code: second_code, ..
        } = glyphs[1]
        else {
            unreachable!()
        };
        assert_eq!(*first_code, 0x0009);
        assert_eq!(*second_code, 0x0041);
    }

    #[test]
    fn cm_concatenation_transforms_subsequent_points() {
        let (doc, resources) = doc_with_page("2 0 0 2 10 10 cm 0 0 5 5 re f");
        let display =
            Interpreter::run_page(&doc, resources, b"2 0 0 2 10 10 cm 0 0 5 5 re f").unwrap();
        match &display.items[0] {
            DisplayItem::Path { segments, .. } => {
                // (0,0) -> scale 2 + translate (10,10) => (10,10).
                assert_eq!(segments[0], PathSegment::MoveTo((10.0, 10.0)));
                // (5,0) -> (2*5+10, 2*0+10) = (20,10).
                assert_eq!(segments[1], PathSegment::LineTo((20.0, 10.0)));
            }
            other => panic!("expected Path, got {other:?}"),
        }
    }

    #[test]
    fn q_q_restores_graphics_state() {
        let (doc, resources) = doc_with_page("1 0 0 rg q 0 1 0 rg Q 10 10 5 5 re f");
        let display =
            Interpreter::run_page(&doc, resources, b"1 0 0 rg q 0 1 0 rg Q 10 10 5 5 re f")
                .unwrap();
        match &display.items[0] {
            DisplayItem::Path { fill_color, .. } => {
                assert_eq!(*fill_color, Color::Rgb(1.0, 0.0, 0.0));
            }
            other => panic!("expected Path, got {other:?}"),
        }
    }

    #[test]
    fn clip_operator_attaches_clip_only_to_subsequent_items() {
        // `W n` fixe un clip 10..50 sans rien peindre ; le rectangle peint
        // ensuite doit porter ce clip, pas l'inverse.
        let content = "10 10 40 40 re W n 0 0 0 rg 0 0 100 100 re f";
        let (doc, resources) = doc_with_page(content);
        let display = Interpreter::run_page(&doc, resources, content.as_bytes()).unwrap();

        // `W n` seul ne produit pas de path peint mais un `sets_clip`+paint=None.
        let clip_setter = display
            .items
            .iter()
            .find(|i| {
                matches!(
                    i,
                    DisplayItem::Path {
                        sets_clip: true,
                        ..
                    }
                )
            })
            .expect("expected a clip-setting path");
        if let DisplayItem::Path { clip, .. } = clip_setter {
            assert!(
                clip.is_none(),
                "the clip-setting item itself has no clip yet"
            );
        }

        let filled = display
            .items
            .iter()
            .find(|i| {
                matches!(
                    i,
                    DisplayItem::Path {
                        paint: PaintOp::Fill,
                        ..
                    }
                )
            })
            .expect("expected the filled rect");
        if let DisplayItem::Path { clip, .. } = filled {
            let clip = clip.as_ref().expect("filled rect should carry the clip");
            assert_eq!(clip.len(), 1);
            assert_eq!(clip[0].fill_rule, FillRule::NonZero);
        } else {
            unreachable!();
        }
    }

    #[test]
    fn nested_clips_intersect_and_restore_on_q() {
        // Clip 0..50 imbriqué avec un clip 20..80 : le rectangle peint à
        // l'intérieur des deux doit porter une chaîne de 2 clips ; après `Q`,
        // le rectangle suivant ne doit plus porter que le premier clip.
        let content = "0 0 50 50 re W n q 20 20 60 60 re W n 0 0 0 rg 0 0 100 100 re f Q 0 0 0 rg 0 0 1 1 re f";
        let (doc, resources) = doc_with_page(content);
        let display = Interpreter::run_page(&doc, resources, content.as_bytes()).unwrap();

        let fills: Vec<&DisplayItem> = display
            .items
            .iter()
            .filter(|i| {
                matches!(
                    i,
                    DisplayItem::Path {
                        paint: PaintOp::Fill,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(fills.len(), 2);

        if let DisplayItem::Path { clip, .. } = fills[0] {
            assert_eq!(clip.as_ref().unwrap().len(), 2);
        } else {
            unreachable!();
        }
        if let DisplayItem::Path { clip, .. } = fills[1] {
            assert_eq!(clip.as_ref().unwrap().len(), 1);
        } else {
            unreachable!();
        }
    }

    #[test]
    fn real_fixture_recovers_unicode_text_and_real_widths() {
        let bytes = include_bytes!("../tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display = Interpreter::run_page(&doc, page.resources.clone(), &content).unwrap();

        let text: String = display
            .items
            .iter()
            .filter_map(|item| match item {
                DisplayItem::Glyph { unicode, .. } => *unicode,
                _ => None,
            })
            .collect();
        assert_eq!(text, "Page 1 - Hello, PDF Manager!");

        assert!(display.items.iter().all(|item| !matches!(
            item,
            DisplayItem::Glyph {
                advance_is_estimated: true,
                ..
            }
        )));
    }

    /// Sprint 57 ("Optimisation performance sur gros fichiers", sprint.md) :
    /// `lookup_font` doit réutiliser le même `Rc<Font>` pour deux appels
    /// consécutifs sur la même référence d'objet indirecte (`/F1 20 0 R`
    /// dans ce fixture), au lieu de reparser le dictionnaire de police à
    /// chaque appel comme avant cette passe.
    #[test]
    fn lookup_font_caches_by_object_reference() {
        let bytes = include_bytes!("../tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        let mut interp = Interpreter::new(&doc, page.resources.clone());

        let first = interp
            .lookup_font("F1")
            .expect("fixture is known to reference an /F1 font resource");
        let second = interp.lookup_font("F1").unwrap();
        assert!(
            Rc::ptr_eq(&first, &second),
            "second lookup_font should reuse the cached Rc<Font> instance, not reload it"
        );
    }

    /// Bout en bout sur un vrai `/Type0`/`CIDFontType2` (`/Identity-H`,
    /// `/CIDToGIDMap /Identity`, sous-ensemble TrueType Monaco réel généré
    /// avec `fonttools subset` — voir
    /// `pdf-core/tests/fixtures/README.md`) : "AB" doit se recomposer
    /// exactement via `/ToUnicode`, avec un vrai contour résolu pour chaque
    /// glyphe (pas `None`) — preuve que le chemin composite de `show_text`
    /// fonctionne sur un PDF réel généré par un outil tiers, pas seulement
    /// sur les fixtures synthétiques de `font.rs`.
    #[test]
    fn real_type0_fixture_recovers_unicode_text_and_real_outlines() {
        let bytes = include_bytes!("../tests/fixtures/type0_cid_truetype.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display = Interpreter::run_page(&doc, page.resources.clone(), &content).unwrap();

        let glyphs: Vec<&DisplayItem> = display
            .items
            .iter()
            .filter(|i| matches!(i, DisplayItem::Glyph { .. }))
            .collect();
        assert_eq!(glyphs.len(), 2);

        let text: String = glyphs
            .iter()
            .filter_map(|item| match item {
                DisplayItem::Glyph { unicode, .. } => *unicode,
                _ => None,
            })
            .collect();
        assert_eq!(text, "AB");

        for glyph in &glyphs {
            let DisplayItem::Glyph {
                outline,
                advance_is_estimated,
                ..
            } = glyph
            else {
                unreachable!()
            };
            assert!(
                outline.as_ref().is_some_and(|o| !o.is_empty()),
                "expected a real outline for each glyph of the Type0 fixture"
            );
            assert!(!advance_is_estimated);
        }
    }

    /// Symétrique de `real_type0_fixture_recovers_unicode_text_and_real_outlines`
    /// pour l'autre variante `/Type0` citée comme manquante dans sprint.md
    /// (Sprint 7-8) : `/CIDFontType0` (CFF CID-keyed, `/FontFile3` sous-type
    /// `CIDFontType0C`), où le code du flux de contenu est le CID résolu via
    /// le charset interne de la table CFF plutôt que via `/CIDToGIDMap`
    /// (`font.rs::cid_glyph_outline`). Sous-ensemble réel de Hiragino Sans GB
    /// (police système CJK CID-keyed, `/ROS Adobe-GB1`).
    #[test]
    fn real_cid_keyed_cff_fixture_recovers_unicode_text_and_real_outlines() {
        let bytes = include_bytes!("../tests/fixtures/type0_cid_cff.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display = Interpreter::run_page(&doc, page.resources.clone(), &content).unwrap();

        let glyphs: Vec<&DisplayItem> = display
            .items
            .iter()
            .filter(|i| matches!(i, DisplayItem::Glyph { .. }))
            .collect();
        assert_eq!(glyphs.len(), 2);

        let text: String = glyphs
            .iter()
            .filter_map(|item| match item {
                DisplayItem::Glyph { unicode, .. } => *unicode,
                _ => None,
            })
            .collect();
        assert_eq!(text, "你好");

        for glyph in &glyphs {
            let DisplayItem::Glyph { outline, .. } = glyph else {
                unreachable!()
            };
            assert!(
                outline.as_ref().is_some_and(|o| !o.is_empty()),
                "expected a real outline for each glyph of the CIDFontType0 fixture"
            );
        }
    }

    #[test]
    fn real_fixture_decodes_embedded_jpeg_image() {
        let bytes = include_bytes!("../tests/fixtures/image_jpeg.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display = Interpreter::run_page(&doc, page.resources.clone(), &content).unwrap();

        let image = display
            .items
            .iter()
            .find_map(|item| match item {
                DisplayItem::Image { pixels, .. } => pixels.as_ref(),
                _ => None,
            })
            .expect("expected a decoded image in the DisplayList");
        assert_eq!(image.width, 120);
        assert_eq!(image.height, 80);
        assert_eq!(image.rgba.len(), 120 * 80 * 4);
    }

    #[test]
    fn real_fixture_decodes_smask_alpha_channel() {
        let bytes = include_bytes!("../tests/fixtures/image_smask.pdf").to_vec();
        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display = Interpreter::run_page(&doc, page.resources.clone(), &content).unwrap();

        let image = display
            .items
            .iter()
            .find_map(|item| match item {
                DisplayItem::Image { pixels, .. } => pixels.as_ref(),
                _ => None,
            })
            .expect("expected a decoded image in the DisplayList");

        // L'image source est uniformément rouge cramoisi à alpha ~128/255
        // (voir pdf-core/tests/fixtures/README.md) : le canal alpha ne doit
        // donc pas être resté à 255 partout (ce qui indiquerait que le
        // /SMask a été ignoré).
        let alphas: Vec<u8> = image.rgba.as_chunks::<4>().0.iter().map(|p| p[3]).collect();
        assert!(alphas.iter().any(|&a| a < 250));
    }

    /// Sprint 13-14 : une annotation (`/Annots`) avec une apparence normale
    /// (`/AP /N`) doit être rendue à la bonne position — son `/BBox`
    /// `[0 0 1 1]` (le carré unité, cas le plus courant en pratique) mappé
    /// sur son `/Rect [100 100 200 150]` doit reproduire ce rectangle
    /// exactement dans l'espace page, pas juste "quelque part".
    #[test]
    fn annotation_appearance_stream_is_rendered_at_the_rect_position() {
        let ap_content = "1 0 0 rg 0 0 1 1 re f";
        let body = format!(
            "%PDF-1.7\n\
             1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\
             2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n\
             3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << >> /Contents 4 0 R /Annots [5 0 R] >>\nendobj\n\
             4 0 obj\n<< /Length 0 >>\nstream\n\nendstream\nendobj\n\
             5 0 obj\n<< /Type /Annot /Subtype /Highlight /Rect [100 100 200 150] \
             /AP << /N 6 0 R >> >>\nendobj\n\
             6 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 1 1] /Length {} >>\n\
             stream\n{}\nendstream\nendobj\n",
            ap_content.len(),
            ap_content
        );
        let mut bytes = body.into_bytes();
        let offset_of = |data: &[u8], needle: &str| -> usize {
            data.windows(needle.len())
                .position(|w| w == needle.as_bytes())
                .unwrap()
        };
        let offsets: Vec<usize> = (1..=6)
            .map(|n| offset_of(&bytes, &format!("{n} 0 obj")))
            .collect();
        let xref_offset = bytes.len();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1);
        for off in &offsets {
            xref.push_str(&format!("{off:010} 00000 n \n"));
        }
        xref.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF",
            offsets.len() + 1,
            xref_offset
        ));
        bytes.extend_from_slice(xref.as_bytes());

        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display = Interpreter::run_page_with_annotations(&doc, &page, &content).unwrap();

        let paths: Vec<&DisplayItem> = display
            .items
            .iter()
            .filter(|i| matches!(i, DisplayItem::Path { .. }))
            .collect();
        assert_eq!(
            paths.len(),
            1,
            "expected exactly the annotation's rectangle"
        );
        match paths[0] {
            DisplayItem::Path {
                segments,
                fill_color,
                ..
            } => {
                assert_eq!(*fill_color, Color::Rgb(1.0, 0.0, 0.0));
                assert_eq!(segments[0], PathSegment::MoveTo((100.0, 100.0)));
                assert_eq!(segments[2], PathSegment::LineTo((200.0, 150.0)));
            }
            other => panic!("expected Path, got {other:?}"),
        }
    }

    /// Une annotation cachée (`/F` bit `Hidden`, valeur 2) ne doit produire
    /// aucun élément de rendu, même si son `/AP` est par ailleurs valide.
    #[test]
    fn hidden_annotation_is_not_rendered() {
        let ap_content = "1 0 0 rg 0 0 1 1 re f";
        let body = format!(
            "%PDF-1.7\n\
             1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\
             2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n\
             3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
             /Resources << >> /Contents 4 0 R /Annots [5 0 R] >>\nendobj\n\
             4 0 obj\n<< /Length 0 >>\nstream\n\nendstream\nendobj\n\
             5 0 obj\n<< /Type /Annot /Subtype /Highlight /Rect [100 100 200 150] \
             /F 2 /AP << /N 6 0 R >> >>\nendobj\n\
             6 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 1 1] /Length {} >>\n\
             stream\n{}\nendstream\nendobj\n",
            ap_content.len(),
            ap_content
        );
        let mut bytes = body.into_bytes();
        let offset_of = |data: &[u8], needle: &str| -> usize {
            data.windows(needle.len())
                .position(|w| w == needle.as_bytes())
                .unwrap()
        };
        let offsets: Vec<usize> = (1..=6)
            .map(|n| offset_of(&bytes, &format!("{n} 0 obj")))
            .collect();
        let xref_offset = bytes.len();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1);
        for off in &offsets {
            xref.push_str(&format!("{off:010} 00000 n \n"));
        }
        xref.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF",
            offsets.len() + 1,
            xref_offset
        ));
        bytes.extend_from_slice(xref.as_bytes());

        let doc = Document::open(bytes).unwrap();
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display = Interpreter::run_page_with_annotations(&doc, &page, &content).unwrap();
        assert!(display.items.is_empty());
    }

    /// Document dont les objets `1..=n` ont pour corps `objects` (objet 1 =
    /// catalogue), avec une table xref exacte.
    fn doc_from_objects(objects: &[String]) -> Document {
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
        Document::open(bytes).unwrap()
    }

    fn stream_object(dict_entries: &str, data: &str) -> String {
        format!(
            "<< {dict_entries} /Length {} >>\nstream\n{data}\nendstream",
            data.len()
        )
    }

    /// Ressources `<< /XObject << /<name> 3 0 R >> >>`.
    fn xobject_resources(name: &str) -> Dictionary {
        let mut xobjects = Dictionary::new();
        xobjects.insert(name, Object::Reference(ObjRef::new(3, 0)));
        let mut resources = Dictionary::new();
        resources.insert("XObject", Object::Dictionary(xobjects));
        resources
    }

    fn catalog_and_pages() -> Vec<String> {
        vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [] /Count 0 >>".to_string(),
        ]
    }

    /// Audit 2026-10-26 #13 : un Form qui s'invoque 10 fois par niveau
    /// exécutait 10¹² flux malgré `MAX_XOBJECT_DEPTH` (hang garanti). Le
    /// budget cumulé par page doit borner le travail total : l'interprétation
    /// se termine, et le nombre d'items reste sous le budget d'invocations.
    #[test]
    fn self_invoking_form_fan_out_is_bounded_per_page() {
        let content = format!("0 0 1 1 re f {}", "/Fx Do ".repeat(10));
        let mut objects = catalog_and_pages();
        objects.push(stream_object(
            "/Type /XObject /Subtype /Form /BBox [0 0 1 1] \
             /Resources << /XObject << /Fx 3 0 R >> >>",
            &content,
        ));
        let doc = doc_from_objects(&objects);

        let display = Interpreter::run_page(&doc, xobject_resources("Fx"), b"/Fx Do").unwrap();
        assert!(!display.items.is_empty());
        assert!(
            display.items.len() <= MAX_FORM_INVOCATIONS_PER_PAGE,
            "{} items",
            display.items.len()
        );
    }

    /// Audit 2026-10-26 #27 : 1000 clips imbriqués (sans `Q`) produisaient
    /// une chaîne de 1000 clips recopiée à chaque `W` (O(n²)). La chaîne est
    /// désormais plafonnée à `MAX_CLIP_DEPTH`.
    #[test]
    fn nested_clip_chain_is_capped() {
        let doc = doc_from_objects(&catalog_and_pages());
        let content = format!("{}0 0 1 1 re f", "0 0 1 1 re W n ".repeat(1000));
        let display = Interpreter::run_page(&doc, Dictionary::new(), content.as_bytes()).unwrap();
        let Some(DisplayItem::Path { clip, .. }) = display.items.last() else {
            panic!("dernier item attendu : le remplissage");
        };
        assert_eq!(clip.as_ref().map(|c| c.len()), Some(MAX_CLIP_DEPTH));
    }

    fn image_document() -> Document {
        let mut objects = catalog_and_pages();
        // Image 2×2 DeviceRGB rouge, en hexadécimal pour rester textuelle.
        objects.push(stream_object(
            "/Type /XObject /Subtype /Image /Width 2 /Height 2 /BitsPerComponent 8 \
             /ColorSpace /DeviceRGB /Filter /ASCIIHexDecode",
            "FF0000FF0000FF0000FF0000>",
        ));
        doc_from_objects(&objects)
    }

    /// Audit 2026-10-26 #28 : chaque `Do` d'une même image redécodait et
    /// gardait sa propre copie RGBA (50 `Do` d'une image 1500×1500 = 450 Mo).
    /// Toutes les occurrences doivent partager un seul bitmap.
    #[test]
    fn repeated_image_do_shares_one_decoded_bitmap() {
        let doc = image_document();
        let content = "/Im0 Do ".repeat(50);
        let display =
            Interpreter::run_page(&doc, xobject_resources("Im0"), content.as_bytes()).unwrap();
        let bitmaps: Vec<&Rc<DecodedImage>> = display
            .items
            .iter()
            .filter_map(|item| match item {
                DisplayItem::Image { pixels, .. } => pixels.as_ref(),
                _ => None,
            })
            .collect();
        assert_eq!(bitmaps.len(), 50);
        assert!(bitmaps.iter().all(|b| Rc::ptr_eq(b, bitmaps[0])));
        assert_eq!(bitmaps[0].rgba.len(), 2 * 2 * 4);
    }

    /// Le budget RGBA par page est vérifié *avant* de décoder : une image
    /// qui le dépasserait n'est pas peinte (`pixels: None`).
    #[test]
    fn image_over_the_page_budget_is_not_decoded() {
        let doc = image_document();
        let mut interp = Interpreter::new(&doc, xobject_resources("Im0"));
        interp.image_bytes_left = 15; // l'image fait 2×2×4 = 16 octets
        interp.run(b"/Im0 Do").unwrap();
        let Some(DisplayItem::Image { pixels, .. }) = interp.display.items.first() else {
            panic!("un item image attendu");
        };
        assert!(pixels.is_none());
    }

    /// Ressources avec une police standard `/F1` (Helvetica, résolue en
    /// Unicode via WinAnsi ; contour via la substitution système sur macOS)
    /// et un `ExtGState` `/GS1` portant un motif de pointillés `/D`.
    fn text_and_dash_resources() -> Dictionary {
        let mut f1 = Dictionary::new();
        f1.insert("Type", Object::Name("Font".into()));
        f1.insert("Subtype", Object::Name("Type1".into()));
        f1.insert("BaseFont", Object::Name("Helvetica".into()));
        f1.insert("Encoding", Object::Name("WinAnsiEncoding".into()));
        let mut fonts = Dictionary::new();
        fonts.insert("F1", Object::Dictionary(f1));
        let mut gs1 = Dictionary::new();
        gs1.insert(
            "D",
            Object::Array(vec![
                Object::Array(vec![Object::Integer(6), Object::Integer(3)]),
                Object::Integer(2),
            ]),
        );
        let mut ext = Dictionary::new();
        ext.insert("GS1", Object::Dictionary(gs1));
        let mut resources = Dictionary::new();
        resources.insert("Font", Object::Dictionary(fonts));
        resources.insert("ExtGState", Object::Dictionary(ext));
        resources
    }

    fn glyph_modes(display: &DisplayList) -> Vec<(Option<char>, TextRenderMode)> {
        display
            .items
            .iter()
            .filter_map(|i| match i {
                DisplayItem::Glyph {
                    unicode,
                    render_mode,
                    ..
                } => Some((*unicode, *render_mode)),
                _ => None,
            })
            .collect()
    }

    /// `Tr` est porté par chaque glyphe ; `Tr 3` (invisible) émet quand même
    /// ses glyphes, avec leur Unicode (extraction/recherche) ; `q`/`Q`
    /// restaure le mode ; un opérande invalide laisse le mode courant.
    #[test]
    fn text_render_mode_is_carried_by_glyphs_and_saved_by_q() {
        let doc = doc_from_objects(&catalog_and_pages());
        let content = b"BT /F1 12 Tf (a) Tj 1 Tr (b) Tj q 3 Tr (c) Tj Q (d) Tj \
                        9 Tr (e) Tj /X Tr (f) Tj 7.0 Tr (g) Tj ET";
        let display = Interpreter::run_page(&doc, text_and_dash_resources(), content).unwrap();
        assert_eq!(
            glyph_modes(&display),
            vec![
                (Some('a'), TextRenderMode::Fill),
                (Some('b'), TextRenderMode::Stroke),
                (Some('c'), TextRenderMode::Invisible),
                (Some('d'), TextRenderMode::Stroke),
                (Some('e'), TextRenderMode::Stroke),
                (Some('f'), TextRenderMode::Stroke),
                (Some('g'), TextRenderMode::Clip),
            ]
        );
    }

    /// Les glyphes portent aussi la couleur et l'épaisseur traçantes
    /// courantes, utilisées par les modes contour (`Tr 1`/`2`/`5`/`6`).
    #[test]
    fn glyph_carries_stroke_color_and_line_width() {
        let doc = doc_from_objects(&catalog_and_pages());
        let content = b"0 0 1 RG 2.5 w BT /F1 12 Tf 2 Tr (a) Tj ET";
        let display = Interpreter::run_page(&doc, text_and_dash_resources(), content).unwrap();
        let Some(DisplayItem::Glyph {
            stroke_color,
            line_width,
            ..
        }) = display.items.first()
        else {
            panic!("glyphe attendu");
        };
        assert_eq!(*stroke_color, Color::Rgb(0.0, 0.0, 1.0));
        assert_eq!(*line_width, 2.5);
    }

    /// `Tr 7` : au `ET`, le contour des glyphes devient un clip pour la
    /// suite (pas pour les glyphes eux-mêmes), retiré par le `Q`.
    #[test]
    fn clip_text_mode_adds_glyph_outlines_to_the_clip_after_et() {
        let doc = doc_from_objects(&catalog_and_pages());
        let content = b"q BT /F1 100 Tf 7 Tr 10 10 Td (H) Tj ET 0 0 300 300 re f Q \
                        0 0 300 300 re f";
        let display = Interpreter::run_page(&doc, text_and_dash_resources(), content).unwrap();
        let Some(DisplayItem::Glyph { outline, clip, .. }) = display.items.first() else {
            panic!("glyphe attendu en premier");
        };
        if outline.is_none() {
            eprintln!("no Helvetica outline on this platform, skipping clip assertions");
            return;
        }
        assert!(clip.is_none(), "le clip texte ne s'applique qu'après ET");
        let fills: Vec<&Option<ClipStack>> = display
            .items
            .iter()
            .filter_map(|i| match i {
                DisplayItem::Path { clip, .. } => Some(clip),
                _ => None,
            })
            .collect();
        assert_eq!(fills.len(), 2);
        let text_clip = fills[0].as_ref().expect("clip texte attendu après ET");
        assert_eq!(text_clip.len(), 1);
        // Contour en espace page : le « H » de 100 pt commence vers x = 10.
        assert!(text_clip[0]
            .segments
            .iter()
            .any(|s| matches!(s, PathSegment::MoveTo((x, _)) if *x > 10.0 && *x < 30.0)));
        assert!(fills[1].is_none(), "Q doit retirer le clip texte");
    }

    /// Tant qu'aucun glyphe n'a de contour (police non résolue), un `Tr 7`
    /// n'ajoute aucun clip : mieux vaut trop peindre que tout masquer.
    #[test]
    fn clip_text_mode_without_outlines_adds_no_clip() {
        let (doc, resources) = doc_with_page("");
        let content = b"BT /Nope 12 Tf 7 Tr (abc) Tj ET 0 0 10 10 re f";
        let display = Interpreter::run_page(&doc, resources, content).unwrap();
        let Some(DisplayItem::Path { clip, .. }) = display.items.last() else {
            panic!("remplissage attendu");
        };
        assert!(clip.is_none());
    }

    fn path_dashes(display: &DisplayList) -> Vec<Option<DashPattern>> {
        display
            .items
            .iter()
            .filter_map(|i| match i {
                DisplayItem::Path { dash, .. } => Some(dash.clone()),
                _ => None,
            })
            .collect()
    }

    /// `d` : motif normalisé, mis à l'échelle de la CTM, sauvegardé par
    /// `q`/`Q`, réservé aux traits ; tableau vide, nul, négatif ou non
    /// numérique = trait plein ; `/D` d'un `ExtGState` aussi pris en compte.
    #[test]
    fn dash_operator_sets_a_normalized_pattern_on_strokes() {
        let doc = doc_from_objects(&catalog_and_pages());
        let content = b"0 0 m 100 0 l [4 2] 1 d S \
                        0 0 m 100 0 l f \
                        q 2 0 0 2 0 0 cm 0 0 m 10 0 l S Q \
                        [3] 0 d 0 0 m 100 0 l S \
                        [] 0 d 0 0 m 100 0 l S \
                        [0 0] 0 d 0 0 m 100 0 l S \
                        [5 -1] 0 d 0 0 m 100 0 l S \
                        [5 /X] 0 d 0 0 m 100 0 l S \
                        /GS1 gs 0 0 m 100 0 l B";
        let display = Interpreter::run_page(&doc, text_and_dash_resources(), content).unwrap();
        let pattern = |array: &[f64], phase: f64| {
            Some(DashPattern {
                array: array.to_vec(),
                phase,
            })
        };
        assert_eq!(
            path_dashes(&display),
            vec![
                pattern(&[4.0, 2.0], 1.0),
                None, // remplissage seul : pas de motif.
                pattern(&[8.0, 4.0], 2.0),
                pattern(&[3.0, 3.0], 0.0),
                None,
                None,
                None,
                None,
                pattern(&[6.0, 3.0], 2.0),
            ]
        );
    }

    /// Entrées hostiles : un tableau `d` démesuré n'est pas recopié et donne
    /// un trait plein ; un motif minuscule reste un motif (c'est le rendu
    /// qui borne le nombre de tirets, voir `DashPattern::fits`).
    #[test]
    fn oversized_dash_array_is_rejected() {
        let doc = doc_from_objects(&catalog_and_pages());
        let content = format!("[{}] 0 d 0 0 m 100 0 l S", "1 ".repeat(100_000));
        let display =
            Interpreter::run_page(&doc, text_and_dash_resources(), content.as_bytes()).unwrap();
        assert_eq!(path_dashes(&display), vec![None]);
    }
}
