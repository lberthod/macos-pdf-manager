//! Types de la « liste d'affichage » (display list) — architecture.md §4.5 :
//! sortie de l'interpréteur de flux de contenu, indépendante du langage
//! d'opérateurs PDF. Consommée par le futur rendu (`pdf-render`) et
//! l'extraction de texte (`pdf-text`).

use std::rc::Rc;

/// Matrice de transformation affine PDF, convention vecteur-ligne :
/// `[x' y' 1] = [x y 1] * [[a b 0][c d 0][e f 1]]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Matrix {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub e: f64,
    pub f: f64,
}

impl Matrix {
    pub const IDENTITY: Matrix = Matrix {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    pub fn new(a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) -> Self {
        Self { a, b, c, d, e, f }
    }

    pub fn translation(tx: f64, ty: f64) -> Self {
        Self::new(1.0, 0.0, 0.0, 1.0, tx, ty)
    }

    /// Compose `self` puis `other` (un point subit d'abord `self`, puis
    /// `other`) : équivalent au produit matriciel `self * other` en
    /// convention vecteur-ligne.
    pub fn then(&self, other: &Matrix) -> Matrix {
        Matrix {
            a: self.a * other.a + self.b * other.c,
            b: self.a * other.b + self.b * other.d,
            c: self.c * other.a + self.d * other.c,
            d: self.c * other.b + self.d * other.d,
            e: self.e * other.a + self.f * other.c + other.e,
            f: self.e * other.b + self.f * other.d + other.f,
        }
    }

    pub fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Color {
    Gray(f64),
    Rgb(f64, f64, f64),
    Cmyk(f64, f64, f64, f64),
}

impl Default for Color {
    fn default() -> Self {
        Color::Gray(0.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillRule {
    NonZero,
    EvenOdd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaintOp {
    None,
    Fill,
    Stroke,
    FillStroke,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PathSegment {
    MoveTo((f64, f64)),
    LineTo((f64, f64)),
    CurveTo {
        c1: (f64, f64),
        c2: (f64, f64),
        to: (f64, f64),
    },
    ClosePath,
}

impl PathSegment {
    /// Le même segment, chaque point transformé par `m` (ex. contour d'un
    /// glyphe en espace em -> espace page via `DisplayItem::Glyph::transform`).
    pub fn transformed(&self, m: &Matrix) -> PathSegment {
        let t = |p: (f64, f64)| m.apply(p.0, p.1);
        match *self {
            PathSegment::MoveTo(p) => PathSegment::MoveTo(t(p)),
            PathSegment::LineTo(p) => PathSegment::LineTo(t(p)),
            PathSegment::CurveTo { c1, c2, to } => PathSegment::CurveTo {
                c1: t(c1),
                c2: t(c2),
                to: t(to),
            },
            PathSegment::ClosePath => PathSegment::ClosePath,
        }
    }
}

/// Mode de rendu du texte (opérateur `Tr`, ISO 32000-1 §9.3.6, tableau 106).
/// Les modes 4 à 7 ajoutent en plus le contour des glyphes au chemin de
/// découpe du texte, appliqué au `ET` (voir `interp`) : le renderer n'a donc
/// à connaître que la partie « peinture » (`fills`/`strokes`).
///
/// Tous les modes, y compris `Invisible` et `Clip`, émettent leurs
/// `DisplayItem::Glyph` : le texte invisible (couche OCR d'un scan, typiquement
/// `Tr 3`) reste ainsi extractible et cherchable par `pdf-text`, seuls les
/// moteurs de rendu s'abstiennent de le peindre.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextRenderMode {
    /// 0 : remplissage (défaut).
    #[default]
    Fill,
    /// 1 : contour.
    Stroke,
    /// 2 : remplissage puis contour.
    FillStroke,
    /// 3 : ni remplissage ni contour (invisible).
    Invisible,
    /// 4 : remplissage + ajout au clip.
    FillClip,
    /// 5 : contour + ajout au clip.
    StrokeClip,
    /// 6 : remplissage, contour + ajout au clip.
    FillStrokeClip,
    /// 7 : ajout au clip seulement.
    Clip,
}

impl TextRenderMode {
    /// Mode correspondant à l'opérande de `Tr` ; `None` hors de 0..=7 (un
    /// flux non conforme garde alors le mode courant).
    pub fn from_operand(value: i64) -> Option<Self> {
        Some(match value {
            0 => Self::Fill,
            1 => Self::Stroke,
            2 => Self::FillStroke,
            3 => Self::Invisible,
            4 => Self::FillClip,
            5 => Self::StrokeClip,
            6 => Self::FillStrokeClip,
            7 => Self::Clip,
            _ => return None,
        })
    }

    /// Le glyphe est rempli (couleur non-traçante).
    pub fn fills(self) -> bool {
        matches!(
            self,
            Self::Fill | Self::FillStroke | Self::FillClip | Self::FillStrokeClip
        )
    }

    /// Le contour du glyphe est tracé (couleur et épaisseur traçantes).
    pub fn strokes(self) -> bool {
        matches!(
            self,
            Self::Stroke | Self::FillStroke | Self::StrokeClip | Self::FillStrokeClip
        )
    }

    /// Le contour du glyphe est ajouté au chemin de découpe du texte.
    pub fn clips(self) -> bool {
        matches!(
            self,
            Self::FillClip | Self::StrokeClip | Self::FillStrokeClip | Self::Clip
        )
    }
}

/// Motif de pointillés d'un trait (opérateur `d`, ISO 32000-1 §8.4.3.6),
/// déjà normalisé par `DashPattern::new` : longueurs alternées « trait /
/// espace » toutes finies et positives, de somme non nulle, en nombre pair, et
/// phase ramenée dans `[0, période)`. Un motif qui ne passe pas cette
/// normalisation (tableau vide, entièrement nul, valeur négative ou non
/// finie, tableau démesuré) n'existe pas : le trait est plein (`None` côté
/// `DisplayItem::Path::dash`).
///
/// Longueurs exprimées dans l'espace page (`interp` les met à l'échelle de la
/// CTM au moment de la peinture), comme les segments du chemin.
#[derive(Debug, Clone, PartialEq)]
pub struct DashPattern {
    pub array: Vec<f64>,
    pub phase: f64,
}

impl DashPattern {
    /// Au-delà, le tableau est jugé non fiable et le trait reste plein. Les
    /// PDF réels n'utilisent que quelques entrées (2 à 8).
    pub const MAX_ENTRIES: usize = 64;

    /// Nombre maximal de tirets qu'un seul chemin peut produire : un motif
    /// minuscule sur un long chemin (entrée non fiable : `[1e-9 1e-9] 0 d`)
    /// ferait sinon générer des milliards de segments. Au-delà, les deux
    /// moteurs de rendu retombent sur un trait plein (voir `fits`), ce qui
    /// garde la parité CPU/GPU.
    pub const MAX_DASHES_PER_PATH: f64 = 100_000.0;

    /// Normalise un motif lu dans un flux de contenu. `None` = trait plein.
    /// Un tableau de longueur impaire est répété une fois (ISO 32000-1
    /// §8.4.3.6 : `[3] 0 d` vaut `[3 3] 0 d`).
    pub fn new(array: Vec<f64>, phase: f64) -> Option<Self> {
        if array.is_empty() || array.len() > Self::MAX_ENTRIES {
            return None;
        }
        if array.iter().any(|v| !v.is_finite() || *v < 0.0) {
            return None;
        }
        let mut array = array;
        if array.len() % 2 == 1 {
            array.extend_from_within(..);
        }
        let period: f64 = array.iter().sum();
        if !(period.is_finite() && period > 0.0) {
            return None;
        }
        let phase = if phase.is_finite() {
            phase.rem_euclid(period)
        } else {
            0.0
        };
        // `rem_euclid` peut renvoyer exactement `period` par arrondi.
        let phase = if phase >= period { 0.0 } else { phase };
        Some(Self { array, phase })
    }

    /// Somme des longueurs du motif (strictement positive par construction).
    pub fn period(&self) -> f64 {
        self.array.iter().sum()
    }

    /// Le même motif, longueurs et phase multipliées par `factor` (CTM, zoom
    /// de rendu). `None` si le résultat n'est plus un motif valide (facteur
    /// nul ou non fini).
    pub fn scaled(&self, factor: f64) -> Option<Self> {
        Self::new(
            self.array.iter().map(|v| v * factor).collect(),
            self.phase * factor,
        )
    }

    /// Le motif peut-il être appliqué à `segments` (espace page) sans
    /// dépasser `MAX_DASHES_PER_PATH` ? La longueur est majorée par celle
    /// des polygones de contrôle (≥ longueur réelle d'une Bézier), donc le
    /// verdict est prudent et identique pour les deux moteurs de rendu.
    pub fn fits(&self, segments: &[PathSegment]) -> bool {
        let length = control_polygon_length(segments);
        let dashes = length / self.period() * (self.array.len() / 2) as f64;
        dashes.is_finite() && dashes <= Self::MAX_DASHES_PER_PATH
    }
}

/// Longueur du chemin en suivant ses polygones de contrôle (majorant de la
/// longueur réelle, sans aplatissement des courbes).
fn control_polygon_length(segments: &[PathSegment]) -> f64 {
    let dist = |a: (f64, f64), b: (f64, f64)| ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
    let mut total = 0.0;
    let mut current = (0.0, 0.0);
    let mut start = (0.0, 0.0);
    for seg in segments {
        match *seg {
            PathSegment::MoveTo(p) => {
                current = p;
                start = p;
            }
            PathSegment::LineTo(p) => {
                total += dist(current, p);
                current = p;
            }
            PathSegment::CurveTo { c1, c2, to } => {
                total += dist(current, c1) + dist(c1, c2) + dist(c2, to);
                current = to;
            }
            PathSegment::ClosePath => {
                total += dist(current, start);
                current = start;
            }
        }
    }
    total
}

/// Un chemin de clip (segments déjà en espace page, transformés par la CTM
/// au moment de `W`/`W*`) accompagné de sa règle de remplissage. Une
/// `DisplayItem` peut porter une chaîne de plusieurs `ClipPath` (clips
/// imbriqués) : la zone effective est leur **intersection**.
///
/// `segments` est partagé (`Rc<[_]>`) plutôt que possédé : chaque nouveau
/// clip recopie la chaîne de ses parents, et un `Vec` imposait de recopier
/// aussi tous leurs segments, soit un coût O(profondeur × taille des
/// clips) par opérateur `W`. Audit 2026-10-26 #27 : un flux de quelques Ko
/// coûtait ainsi 12 s (CPU) à 42 s (GPU) de rendu. Avec `Rc`, cloner un
/// `ClipPath` ne copie qu'un pointeur.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipPath {
    pub segments: Rc<[PathSegment]>,
    pub fill_rule: FillRule,
}

/// Chaîne de clips actifs au moment où l'item a été émis (voir `ClipPath`) ;
/// `Rc` pour partager la même chaîne entre les nombreux items peints sous le
/// même état de clip sans la recopier.
pub type ClipStack = Rc<Vec<ClipPath>>;

#[derive(Debug, Clone, PartialEq)]
pub enum DisplayItem {
    Path {
        segments: Vec<PathSegment>,
        paint: PaintOp,
        fill_rule: FillRule,
        fill_color: Color,
        stroke_color: Color,
        line_width: f64,
        /// Alpha non-traçant (`ca` d'un `ExtGState`, ISO 32000-1 §8.4.5),
        /// 1.0 = opaque. Seul `/ca`/`/CA` sont gérés (voir `interp::gs`) ;
        /// pas de groupes de transparence ni de modes de fusion.
        fill_alpha: f64,
        /// Alpha traçant (`CA` d'un `ExtGState`) — voir `fill_alpha`.
        stroke_alpha: f64,
        /// Motif de pointillés du trait (opérateur `d`), déjà à l'échelle de
        /// la CTM ; `None` = trait plein. Ignoré si `paint` ne trace pas.
        dash: Option<DashPattern>,
        /// Le chemin délimite aussi la zone de clip courante (opérateur
        /// `W`/`W*`) — n'affecte que les items *suivants* (voir `clip`),
        /// pas ce chemin lui-même (sémantique PDF : le nouveau clip prend
        /// effet après le prochain opérateur de peinture).
        sets_clip: bool,
        /// Clip actif appliqué à cet item lui-même (hérité de l'état
        /// graphique au moment de son émission ; `None` = pas de clip).
        clip: Option<ClipStack>,
    },
    /// Un glyphe positionné. `code` est le code de caractère brut tel
    /// qu'il apparaît dans la chaîne du flux de contenu. `unicode` est
    /// résolu via `/Encoding` + `/Differences` (Sprint 7-8) quand la police
    /// est une police simple 1 octet reconnue ; `None` sinon (police
    /// composite `/Type0` ou absente des ressources). `advance_is_estimated`
    /// signale que l'avance utilisée pour positionner le glyphe *suivant*
    /// est une heuristique constante plutôt qu'une largeur de police réelle.
    /// `outline` contient le contour vectoriel du glyphe (espace em, déjà
    /// combiné à `transform` pour obtenir l'espace page) quand une police
    /// TrueType intégrée fournit un contour réel (Sprint 7-8+) ; `None` si
    /// aucun contour n'est disponible (police standard non intégrée,
    /// CFF/Type1, ou glyphe absent du `cmap`) — le glyphe n'est alors pas
    /// dessinable tel quel par le rendu (voir `pdf-render`).
    ///
    /// `render_mode` (opérateur `Tr`) dit si le glyphe est rempli (`color`),
    /// tracé (`stroke_color`, épaisseur `line_width` en espace page, même
    /// convention que `Path::line_width`), les deux, ou pas peint du tout
    /// (`Tr 3`/`Tr 7`) — l'item est émis dans tous les cas pour que
    /// l'extraction de texte le voie (voir `TextRenderMode`).
    Glyph {
        font: String,
        code: u32,
        unicode: Option<char>,
        transform: Matrix,
        color: Color,
        advance_is_estimated: bool,
        outline: Option<Vec<PathSegment>>,
        clip: Option<ClipStack>,
        render_mode: TextRenderMode,
        stroke_color: Color,
        line_width: f64,
    },
    /// XObject image. `pixels` est `None` si le décodage a échoué ou si le
    /// format n'est pas supporté (`CCITTFaxDecode`, `JBIG2Decode`,
    /// `JPXDecode`, espaces colorimétriques indexés/Separation, profondeurs
    /// autres que 8 bits/composante — voir `image.rs`).
    ///
    /// `Rc` : la même image dessinée par plusieurs `Do` (ou plusieurs
    /// invocations d'un Form XObject) partage un seul bitmap décodé au lieu
    /// d'en garder une copie RGBA complète par occurrence (audit 2026-10-26
    /// #28 : 50 `Do` d'une image 1500×1500 retenaient 450 Mo).
    Image {
        resource: String,
        transform: Matrix,
        pixels: Option<Rc<DecodedImage>>,
        clip: Option<ClipStack>,
    },
}

/// Image bitmap déjà décodée en RGBA8, prête à dessiner — voir `image.rs`.
/// L'unité image PDF ([0,1]×[0,1]) correspond à ce bitmap ; c'est `transform`
/// (sur `DisplayItem::Image`) qui la positionne dans l'espace de la page.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` octets, RGBA8 (**straight**, non prémultiplié)
    /// ligne par ligne depuis le haut de l'image (convention raster
    /// standard). Alpha vaut 255 partout sauf si un `/SMask` a été résolu
    /// (voir `image.rs::apply_soft_mask`) ; `pdf-render` doit prémultiplier
    /// avant de construire un `tiny_skia::Pixmap`.
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DisplayList {
    pub items: Vec<DisplayItem>,
}

impl DisplayList {
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_matrix_is_noop() {
        assert_eq!(Matrix::IDENTITY.apply(3.0, 4.0), (3.0, 4.0));
    }

    #[test]
    fn translation_then_scale_composes_correctly() {
        let translate = Matrix::translation(10.0, 20.0);
        let scale = Matrix::new(2.0, 0.0, 0.0, 2.0, 0.0, 0.0);
        // Point (1,1) -> translate -> (11,21) -> scale -> (22,42).
        let combined = translate.then(&scale);
        assert_eq!(combined.apply(1.0, 1.0), (22.0, 42.0));
    }

    #[test]
    fn text_render_modes_map_operands_and_paint_flags() {
        let modes: Vec<_> = (0..8)
            .map(|v| TextRenderMode::from_operand(v).unwrap())
            .collect();
        let flags: Vec<(bool, bool, bool)> = modes
            .iter()
            .map(|m| (m.fills(), m.strokes(), m.clips()))
            .collect();
        assert_eq!(
            flags,
            vec![
                (true, false, false),
                (false, true, false),
                (true, true, false),
                (false, false, false),
                (true, false, true),
                (false, true, true),
                (true, true, true),
                (false, false, true),
            ]
        );
        assert_eq!(TextRenderMode::from_operand(8), None);
        assert_eq!(TextRenderMode::from_operand(-1), None);
    }

    #[test]
    fn dash_pattern_normalizes_or_rejects_untrusted_input() {
        // Vide, tout à zéro, négatif, non fini, démesuré : trait plein.
        assert_eq!(DashPattern::new(vec![], 0.0), None);
        assert_eq!(DashPattern::new(vec![0.0, 0.0], 0.0), None);
        assert_eq!(DashPattern::new(vec![3.0, -1.0], 0.0), None);
        assert_eq!(DashPattern::new(vec![3.0, f64::NAN], 0.0), None);
        assert_eq!(DashPattern::new(vec![f64::INFINITY, 1.0], 0.0), None);
        assert_eq!(
            DashPattern::new(vec![1.0; DashPattern::MAX_ENTRIES + 1], 0.0),
            None
        );
        // Longueur impaire : répétée. Phase ramenée dans la période, même
        // négative ou non finie.
        let odd = DashPattern::new(vec![3.0], 7.0).unwrap();
        assert_eq!(odd.array, vec![3.0, 3.0]);
        assert_eq!(odd.phase, 1.0);
        assert_eq!(DashPattern::new(vec![2.0, 2.0], -1.0).unwrap().phase, 3.0);
        assert_eq!(
            DashPattern::new(vec![2.0, 2.0], f64::INFINITY)
                .unwrap()
                .phase,
            0.0
        );
        // Un zéro isolé est permis (points avec un capuchon rond).
        assert!(DashPattern::new(vec![0.0, 2.0], 0.0).is_some());
        assert_eq!(
            DashPattern::new(vec![1.0, 1.0], 0.0).unwrap().scaled(0.0),
            None
        );
    }

    #[test]
    fn dash_pattern_fits_bounds_the_dash_count() {
        let line = [
            PathSegment::MoveTo((0.0, 0.0)),
            PathSegment::LineTo((1000.0, 0.0)),
        ];
        assert!(DashPattern::new(vec![3.0, 2.0], 0.0).unwrap().fits(&line));
        assert!(!DashPattern::new(vec![1e-6, 1e-6], 0.0).unwrap().fits(&line));
    }
}
