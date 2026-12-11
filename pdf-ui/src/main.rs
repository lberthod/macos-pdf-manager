// Pas de console Windows derrière la fenêtre en release (garde la console
// en debug pour les logs `eprintln!`).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! Viewer PDF (egui) — architecture.md §8.1 : "commencer le prototype en
//! egui pour valider les flux, migrer le chrome vers natif ensuite". Ce
//! binaire parle à `pdf-app::Session` pour l'état de session (document
//! ouvert, page courante, rendu) — voir STATUS.md, ce n'est plus un
//! raccourci direct vers `pdf-core`/`pdf-render`.
//!
//! Fonctionnalités : ouverture de fichier (dialogue natif via `rfd`),
//! navigation page suivante/précédente, zoom par boutons, par
//! molette+Ctrl/pincement trackpad (`egui::InputState::zoom_delta`,
//! re-rasterisation à chaque cran, pas un agrandissement d'image) **et**
//! "Ajuster à la largeur"/"Ajuster à la page", recherche texte
//! (`Session::find_pages_containing`) qui saute d'occurrence en occurrence
//! page par page **avec surlignage** des résultats sur la page affichée
//! (`Session::find_matches_on_current_page`), panneau de miniatures
//! cliquables et panneau de signets (`/Outlines`, `Session::outline`) pour
//! naviguer directement à une page, un mode **défilement continu**
//! (`egui::ScrollArea::show_rows`, virtualisé : seules les pages proches de
//! la zone visible sont rastérisées) qui affiche toutes les pages empilées
//! verticalement au lieu d'une à la fois, et la **sélection de texte à la
//! souris** (glisser/double-clic/triple-clic sur la page en mode page
//! unique, via `Session::char_index_at_on_current_page`/
//! `selection_on_current_page`) avec copie dans le presse-papiers (bouton
//! ou ⌘C) et surlignage/soulignement/barré `/Highlight`/`/Underline`/
//! `/StrikeOut` (boutons, réutilisent la sélection courante), ajout de
//! texte libre et remplacement de texte par superposition (#30/#40, dialogue
//! modale de saisie), manipulation de pages (insérer/supprimer/pivoter/
//! réordonner par glisser-déposer/fusionner/extraire, panneau miniatures),
//! impression (délégation à Aperçu via AppleScript) et export optimisé.
//!
//! **Onglets multi-documents (Sprint 49)** : `ViewerApp` porte `Vec<DocumentTab>`
//! — chaque onglet a sa propre `Session`, son propre thread de rendu en
//! arrière-plan (`render_worker`) et tout son état d'affichage (zoom,
//! sélection, recherche...), complètement indépendant des autres onglets.
//! `ViewerApp` ne porte que ce qui est réellement global à l'application :
//! la barre de menus native, le backend GPU partagé, et la liste
//! d'onglets elle-même. Voir `DocumentTab` pour l'état par document et
//! `ViewerApp` pour la coordination (barre d'onglets, routage des commandes
//! du menu natif vers l'onglet actif).
//!
//! Raccourcis clavier (`DocumentTab::handle_keyboard_shortcuts`) : ⌘F (focus
//! recherche), ⌘G (focus "aller à la page"), ⌘+/⌘-/⌘0 (zoom), flèches
//! gauche/droite et Page Haut/Bas (page précédente/suivante — désactivés
//! tant qu'un champ de texte a le focus), en plus de ⌘Z/⌘⇧Z
//! (annuler/rétablir), ⌘S (enregistrer), ⌘P (imprimer), ⌘T (nouvel onglet)
//! et ⌘W (fermer l'onglet) câblés via le menu natif (voir `native_menu.rs`).
//!
//! Limitations connues : sélection de texte en mode défilement continu
//! (page unique seulement), indicateur de modifications non sauvegardées,
//! hauteur de ligne du défilement continu dérivée de la page 0 uniquement
//! (documents à pages de tailles hétérogènes mal gérés).

#[cfg(target_os = "macos")]
mod native_menu;
mod render_worker;

use eframe::egui;
#[cfg(target_os = "macos")]
use native_menu::{MenuCommand, NativeMenu};
use pdf_app::Session;
use render_worker::{RenderKind, RenderWorker, WorkerOutput};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

const ZOOM_MIN: f32 = 0.25;
const ZOOM_MAX: f32 = 4.0;
/// Identifiant stable du champ de recherche, pour pouvoir lui donner le
/// focus depuis `⌘F` (`handle_keyboard_shortcuts`) sans dépendre de l'ordre
/// d'appel des widgets `egui` dans la frame.
const SEARCH_FIELD_ID: &str = "search_query_field";
/// Identifiant stable du champ "Aller à la page", pour lui donner le focus
/// depuis `⌘G` (`handle_keyboard_shortcuts`), symétrique de `SEARCH_FIELD_ID`.
const GOTO_PAGE_FIELD_ID: &str = "goto_page_field";
/// Échelle de rendu des miniatures (page 612pt de large -> ~92px).
const THUMBNAIL_SCALE: f64 = 0.15;
/// Nombre maximal de miniatures gardées en mémoire à la fois
/// (AUDIT_FIXES_2026-09-03.md #13) — un cache LRU simple (éviction de la plus
/// ancienne), pas borné en Mo : suffisant, `THUMBNAIL_SCALE` gardant chaque
/// texture petite.
const THUMBNAIL_CACHE_CAPACITY: usize = 200;
/// Pages gardées en cache de part et d'autre des lignes visibles du
/// défilement continu (audit 2026-10-26 #17) — de quoi faire défiler d'une
/// ou deux pages sans réafficher d'espace réservé, sans pour autant garder
/// tout le document en textures.
const CONTINUOUS_CACHE_MARGIN: usize = 2;
/// Plafond mémoire du cache de textures du défilement continu (audit
/// 2026-10-26 #17), en octets RGBA. Au fort zoom sur écran Retina, une seule
/// page peut peser une centaine de Mo : au-delà du plafond, les pages hors
/// écran les plus éloignées sont évincées d'abord ; les pages visibles ne
/// le sont jamais (sinon elles clignoteraient en boucle).
const CONTINUOUS_CACHE_MAX_BYTES: usize = 512 * 1024 * 1024;
/// Thème appliqué au démarrage, partagé par le thème `egui` et l'apparence
/// AppKit (audit 2026-10-26 #41 : les deux partaient d'états différents).
const INITIAL_DARK_MODE: bool = true;
/// Âge au-delà duquel un fichier temporaire d'impression est supprimé (audit
/// 2026-10-26 #29) — largement de quoi laisser Aperçu ouvrir et imprimer le
/// document avant qu'il disparaisse.
const PRINT_TEMP_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// Préfixe des fichiers temporaires d'impression, voir `print_temp_dir`.
const PRINT_TEMP_PREFIX: &str = "papyruspdf_print_";
/// Densité de rendu minimale (pixels bitmap par point PDF), indépendante de
/// `ctx.pixels_per_point()`. Sur un écran externe non-Retina (souvent 1.0),
/// se caler uniquement sur la densité de l'écran donne un rendu peu
/// suréchantillonné (arêtes de glyphes crénelées/floues, visibles surtout
/// sur les fûts verticaux/horizontaux faute de hinting TrueType, voir
/// `pdf-render`). Sur-échantillonner à au moins 2x lisse ces arêtes même
/// quand `pixels_per_point() == 1.0`, au prix d'un peu plus de calcul/mémoire
/// texture.
const MIN_RENDER_DENSITY: f32 = 2.0;

/// Densité de rendu effective à utiliser pour rastériser une page/miniature :
/// au moins `MIN_RENDER_DENSITY`, ou plus si l'écran est un Retina >2x.
fn render_density(ctx: &egui::Context) -> f32 {
    ctx.pixels_per_point().max(MIN_RENDER_DENSITY)
}
/// Jaune translucide pour le surlignage des résultats de recherche.
const HIGHLIGHT_COLOR: egui::Color32 = egui::Color32::from_rgba_premultiplied(90, 85, 10, 90);
/// Bleu translucide pour la sélection de texte à la souris.
const SELECTION_COLOR: egui::Color32 = egui::Color32::from_rgba_premultiplied(20, 60, 110, 90);
/// Contour des annotations existantes (panneau "annotations", Sprint 20).
const ANNOTATION_OUTLINE_COLOR: egui::Color32 = egui::Color32::from_rgb(200, 60, 200);
/// Contour des champs de formulaire texte cliquables (Sprint 23) — distinct
/// de `ANNOTATION_OUTLINE_COLOR` pour ne pas laisser croire qu'un champ est
/// une annotation supprimable comme les autres.
const FORM_FIELD_OUTLINE_COLOR: egui::Color32 = egui::Color32::from_rgb(30, 140, 200);
/// Contour des cases à cocher cliquables (Sprint 52, #43 suite) — même
/// teinte que `FORM_FIELD_OUTLINE_COLOR` (même famille "champ de
/// formulaire"), un remplissage translucide indique en plus l'état coché.
const CHECKBOX_FIELD_OUTLINE_COLOR: egui::Color32 = egui::Color32::from_rgb(30, 140, 200);

/// Palette de couleurs de l'application (mode sombre) — voir `apply_theme`.
/// Choisie pour un contraste net texte/fond (le thème `egui::Visuals::dark()`
/// par défaut utilisait des gris moyens qui rendaient plusieurs commandes
/// difficiles à distinguer d'un état désactivé).
mod theme {
    use egui::Color32;

    pub const BACKGROUND: Color32 = Color32::from_rgb(0x11, 0x13, 0x18);
    pub const PANEL: Color32 = Color32::from_rgb(0x1A, 0x1D, 0x24);
    pub const SURFACE: Color32 = Color32::from_rgb(0x21, 0x25, 0x2D);
    pub const HOVERED: Color32 = Color32::from_rgb(0x27, 0x2B, 0x35);
    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xF4, 0xF5, 0xF7);
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(0x9C, 0xA3, 0xAF);
    pub const ACCENT: Color32 = Color32::from_rgb(0x4F, 0x8C, 0xFF);
    // Pas de `SUCCESS` pour l'instant : rien n'affiche encore de
    // confirmation de sauvegarde/succès dans cette passe — à ajouter avec
    // ce ton (#3CCB8E) le jour où une telle confirmation existe, plutôt que
    // de garder une constante inutilisée.
    pub const DANGER: Color32 = Color32::from_rgb(0xFF, 0x5C, 0x65);
    pub const BORDER: Color32 = Color32::from_rgb(0x30, 0x35, 0x41);
}

/// Applique la palette `theme` et des réglages d'espacement/de taille de
/// contrôle cohérents (boutons d'au moins 32px de haut, coins arrondis,
/// espacements par pas de 8/12/16px) — appelé une fois au démarrage et à
/// chaque bascule clair/sombre (`native_menu::toggle_dark_mode`). Le mode
/// clair reste le thème `egui::Visuals::light()` par défaut (aucune palette
/// dédiée demandée pour l'instant) mais reçoit les mêmes réglages de taille.
fn apply_theme(ctx: &egui::Context, dark: bool) {
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };

    if dark {
        visuals.override_text_color = None;
        visuals.window_fill = theme::PANEL;
        visuals.panel_fill = theme::PANEL;
        visuals.extreme_bg_color = theme::BACKGROUND;
        visuals.faint_bg_color = theme::SURFACE;
        visuals.code_bg_color = theme::SURFACE;
        visuals.hyperlink_color = theme::ACCENT;
        visuals.error_fg_color = theme::DANGER;
        visuals.warn_fg_color = egui::Color32::from_rgb(0xE0, 0xA8, 0x3C);
        visuals.selection.bg_fill = theme::ACCENT;
        visuals.selection.stroke = egui::Stroke::new(1.0_f32, theme::TEXT_PRIMARY);

        // Boutons/commandes au repos : un fond nettement plus clair que le
        // panneau qui les porte, pour qu'ils se lisent comme des surfaces
        // cliquables plutôt que du texte plat (plainte initiale : "Miniatures/
        // Signets/Continu ressemblent à du texte, pas à des panneaux
        // interactifs").
        visuals.widgets.noninteractive.bg_fill = theme::PANEL;
        visuals.widgets.noninteractive.fg_stroke =
            egui::Stroke::new(1.0_f32, theme::TEXT_SECONDARY);
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, theme::BORDER);

        visuals.widgets.inactive.bg_fill = theme::SURFACE;
        visuals.widgets.inactive.weak_bg_fill = theme::SURFACE;
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, theme::TEXT_PRIMARY);
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, theme::BORDER);

        visuals.widgets.hovered.bg_fill = theme::HOVERED;
        visuals.widgets.hovered.weak_bg_fill = theme::HOVERED;
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, theme::TEXT_PRIMARY);
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, theme::ACCENT);

        visuals.widgets.active.bg_fill = theme::ACCENT;
        visuals.widgets.active.weak_bg_fill = theme::ACCENT;
        visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, theme::TEXT_PRIMARY);
        visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, theme::ACCENT);

        visuals.widgets.open.bg_fill = theme::HOVERED;
        visuals.widgets.open.weak_bg_fill = theme::HOVERED;
        visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0_f32, theme::TEXT_PRIMARY);
        visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0_f32, theme::ACCENT);
    }

    let rounding = egui::Rounding::same(6.0);
    for widgets in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widgets.rounding = rounding;
    }
    visuals.window_rounding = egui::Rounding::same(8.0);
    visuals.menu_rounding = egui::Rounding::same(8.0);

    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    // Contrôles d'au moins 32px de haut (la plainte "boutons minuscules,
    // difficiles à identifier rapidement" venait pour partie de la hauteur
    // par défaut d'`egui`, ~18-20px) et un espacement généreux par pas de
    // 8/12/16px plutôt que les 3-4px par défaut.
    style.spacing.interact_size.y = 32.0;
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.menu_margin = egui::Margin::same(8.0);
    style.spacing.window_margin = egui::Margin::same(12.0);
    ctx.set_style(style);
}

/// Sépare un groupe logique de contrôles de la barre d'outils (Ouvrir,
/// navigation, zoom, sélection...) du précédent par un trait vertical.
///
/// Version précédente : ces groupes étaient enveloppés dans un `Frame`
/// (fond `theme::SURFACE`, coins arrondis) niché dans un `ui.horizontal(...)`
/// intermédiaire, à l'intérieur du conteneur `horizontal_wrapped` de la barre
/// d'outils. Ça produisait une belle "carte" par groupe — mais ne passait
/// **jamais** à la ligne (bug constaté à l'écran, pas seulement théorique) :
/// `ui.horizontal(...)` calcule sa taille "désirée" comme l'espace *restant*
/// sur la ligne courante (`available_size_before_wrap`), donc pour le calcul
/// de retour à la ligne du parent, un tel groupe composite "tient" toujours
/// exactement dans ce qu'il reste — par construction, jamais en trop — et ne
/// déclenche donc jamais de retour à la ligne. Seuls les widgets "feuille"
/// (`ui.button`, `ui.label`, `ui.separator`...), dont la taille réelle est
/// connue **avant** d'être placés, participent correctement au calcul de
/// `horizontal_wrapped`. D'où l'abandon du `Frame` composite : chaque bouton
/// est ajouté directement sur la `Ui` en cours, seul un `ui.separator()` (lui
/// aussi un widget feuille, donc fiable pour le retour à la ligne) marque la
/// frontière entre deux groupes — un groupe individuel peut désormais se
/// couper en plein milieu si la fenêtre est très étroite (compromis accepté :
/// mieux vaut un groupe coupé qu'une barre qui déborde silencieusement hors
/// de la fenêtre sans jamais revenir à la ligne).
fn toolbar_group<R>(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.separator();
    add_contents(ui)
}

/// Remplace `ui.add_enabled_ui(enabled, ...)` **à l'intérieur d'un
/// `horizontal_wrapped`** — `add_enabled_ui` est un `Ui::scope` déguisé, donc
/// souffre exactement du même défaut que l'ancien `Frame` de `toolbar_group`
/// (voir sa doc) : le second bug rapporté sur cette barre d'outils (le
/// bouton "Rechercher" compressé en une colonne d'une lettre par ligne,
/// reproduit par `real_toolbar_never_paints_outside_a_narrow_window`) venait
/// de là, pas du premier correctif. Ici, `add_contents` s'exécute
/// directement sur la `Ui` reçue — aucune sous-`Ui` n'est créée, donc chaque
/// bouton/étiquette ajouté à l'intérieur reste un widget "feuille" ordinaire
/// pour le calcul de retour à la ligne du parent. `ui.set_enabled`/`is_enabled`
/// appliquent juste l'effet visuel (grisé, non cliquable) sans toucher à la
/// disposition ; l'état précédent est restauré après coup pour ne pas
/// contaminer les groupes suivants, qui partagent la même `Ui`.
#[allow(deprecated)]
fn with_enabled<R>(
    ui: &mut egui::Ui,
    enabled: bool,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let was_enabled = ui.is_enabled();
    ui.set_enabled(was_enabled && enabled);
    let result = add_contents(ui);
    ui.set_enabled(was_enabled);
    result
}
/// Taille de police par défaut du texte ajouté/remplacé (Sprint 20) — pas de
/// réglage utilisateur pour l'instant, comme `pdf-cli add-text`/`replace-text`.
const DEFAULT_TEXT_FONT_SIZE: f64 = 14.0;
/// Largeur/hauteur (points page) de la boîte par défaut d'un nouveau texte
/// libre ajouté au clic (Sprint 20, #30) — l'utilisateur ne redimensionne pas
/// encore la boîte lui-même, voir la limitation documentée dans STATUS.md.
const NEW_TEXT_BOX_SIZE: (f64, f64) = (220.0, 24.0);
/// Demi-côté (pixels écran) d'une poignée de redimensionnement d'annotation
/// (#32) — même valeur pour la zone dessinée et la zone cliquable/glissable.
const ANNOTATION_HANDLE_HALF: f32 = 5.0;
/// Taille minimale (points page) qu'un redimensionnement d'annotation peut
/// atteindre — évite un rect dégénéré (largeur/hauteur nulle ou négative) si
/// l'utilisateur glisse une poignée au-delà du coin opposé.
const ANNOTATION_MIN_SIZE: f64 = 4.0;

/// Un coin du rectangle d'une annotation sélectionnée (#32) — celui que
/// l'utilisateur a saisi pour redimensionner par glissement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Glissement en cours sur `selected_annotation` (#32) — déplacement
/// (translation, taille inchangée) ou redimensionnement par un coin. Les deux
/// capturent le rect *au début* du glissement (`start_rect`) et la position
/// écran de départ (`start_pointer`) : le rect affiché à chaque frame est
/// recalculé depuis ce point de départ plutôt qu'accumulé delta par delta,
/// pour éviter toute dérive numérique sur un glissement long.
#[derive(Debug, Clone, Copy)]
enum AnnotationDrag {
    Move {
        start_pointer: egui::Pos2,
        start_rect: [f64; 4],
    },
    Resize {
        corner: Corner,
        start_pointer: egui::Pos2,
        start_rect: [f64; 4],
    },
}

/// Ce que fait `text_modal` une fois l'utilisateur ayant validé sa saisie
/// (Sprint 20) — `AddFreeText` pour #30 (ajouter du texte), `ReplaceText`
/// pour #40 (remplacer un texte existant par superposition, réutilise la
/// sélection courante).
enum PendingTextAction {
    AddFreeText {
        rect: [f64; 4],
    },
    ReplaceText {
        rect: [f64; 4],
    },
    /// Remplir un champ de formulaire texte au clic (Sprint 23) — la
    /// modale est préremplie avec la valeur actuelle du champ plutôt que
    /// vide, contrairement aux deux autres variantes.
    FillForm {
        field_name: String,
    },
}

/// État de la boîte de dialogue modale de saisie de texte (Sprint 20) —
/// une seule à la fois, partagée entre "ajouter du texte" et "remplacer le
/// texte sélectionné" (`action` distingue laquelle des deux valider).
struct TextInputModal {
    action: PendingTextAction,
    input: String,
}

/// État de la fenêtre de réglage couleur/opacité d'une annotation (#32,
/// Sprint 55) — préremplie avec la couleur actuelle de l'annotation (voir
/// `pdf_app::AnnotationInfo::color`) et une opacité par défaut de 1.0 (pas
/// lue depuis `/AP`, qui n'est pas exposé jusqu'ici — un réglage explicite
/// de l'opacité écrase donc toujours la valeur précédente, y compris
/// `HIGHLIGHT_FILL_ALPHA`).
struct AnnotationStylePopup {
    annot_index: usize,
    color: [f32; 3],
    opacity: f32,
}

/// Fenêtre de saisie de mot de passe (Sprint 58, `audit50quest.md` #50) —
/// ouverte par `open_path` quand `Session::open` échoue avec
/// `SessionOpenError::IncorrectPassword` (mot de passe vide implicite
/// refusé par le document). `error` porte le message d'un essai précédent
/// raté dans **cette même** fenêtre (pas l'erreur générique `DocumentTab::error`,
/// pour ne pas fermer la fenêtre à chaque nouvel essai).
struct PasswordPrompt {
    path: PathBuf,
    input: String,
    error: Option<String>,
}

fn main() -> eframe::Result<()> {
    // Backend `wgpu` plutôt que le `glow` par défaut d'eframe : condition
    // nécessaire pour partager le `Device`/`Queue` d'eframe avec
    // `pdf-render-gpu` (voir `ViewerApp::new` et
    // `pdf_render_gpu::GpuRenderer::from_shared`) — sans quoi ce backend
    // devrait renégocier son propre device à chaque page (voir la doc de
    // module de `pdf-render-gpu`, le problème que cette intégration résout).
    // Icône de fenêtre/dock en `cargo run` (hors bundle `.app`, qui utilise
    // `icons/icon.icns` via `[package.metadata.bundle]`, voir Cargo.toml) :
    // sans elle, `eframe` affiche l'icône Rust générique par défaut.
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../icons/icon_256.png"))
        .expect("icône embarquée invalide");
    // Audit 2026-10-26 #29 : restes d'impressions de sessions précédentes.
    prune_print_temp_files(&print_temp_dir(), SystemTime::now(), PRINT_TEMP_MAX_AGE);
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default().with_icon(icon),
        ..Default::default()
    };
    eframe::run_native(
        "PapyrusPDF",
        options,
        Box::new(|cc| {
            apply_theme(&cc.egui_ctx, INITIAL_DARK_MODE);
            let gpu = cc.wgpu_render_state.as_ref().map(|rs| {
                pdf_render_gpu::GpuRenderer::from_shared(rs.device.clone(), rs.queue.clone())
            });
            // La barre de menus native n'est **pas** installée ici : ce
            // callback tourne avant que la boucle d'événements `winit`
            // démarre réellement, et `winit` installe son propre menu par
            // défaut (juste "Quitter") au démarrage de cette boucle — après
            // ce callback. L'installer ici risquait donc de se faire
            // silencieusement écraser. `ViewerApp::update` l'installe plutôt
            // à sa toute première frame, garantie de tourner une fois la
            // boucle `winit`/AppKit pleinement démarrée.
            Ok(Box::new(ViewerApp::new(
                std::env::args().nth(1).map(PathBuf::from),
                gpu,
            )))
        }),
    )
}

/// Résultat de `DocumentTab::update_content` transmis à `ViewerApp` — pour
/// l'instant, seule l'ouverture d'un nouveau document (bouton "Ouvrir…" de
/// la barre d'outils d'un onglet) doit remonter au niveau de l'application
/// (elle crée un **nouvel onglet**, elle ne remplace jamais le contenu de
/// l'onglet courant — voir la doc de module).
#[derive(Default)]
struct DocumentTabOutcome {
    open_in_new_tab: Option<PathBuf>,
}

/// État complet d'un document ouvert dans un onglet (Sprint 49) — tout ce
/// qui était auparavant un champ direct de `ViewerApp` avant l'introduction
/// des onglets multi-documents, à l'exception du backend GPU partagé (cloné
/// une fois à la création, voir `gpu`) et de la barre de menus native (une
/// seule pour toute l'application, portée par `ViewerApp`).
struct DocumentTab {
    session: Option<Session>,
    zoom: f32,
    /// Mis à `true` par le bouton "Ajuster à la largeur" ; consommé au
    /// prochain rendu du `CentralPanel` (mode page unique), seul endroit où
    /// la largeur disponible réelle (`ui.available_width()`) est connue.
    fit_width_requested: bool,
    /// Comme `fit_width_requested`, pour le bouton "↕ Ajuster à la page"
    /// (Sprint 21, #10) — consommé au prochain rendu du `CentralPanel`, où
    /// `ui.available_size()` (largeur **et** hauteur) est connue.
    fit_page_requested: bool,
    texture: Option<egui::TextureHandle>,
    /// (page affichée, zoom affiché, densité de pixels affichée) par la
    /// texture courante — sert à détecter qu'un nouveau rendu est
    /// nécessaire sans re-rasteriser à chaque frame. La densité
    /// (`ctx.pixels_per_point()`) fait partie de la clé : sans elle, une
    /// page déjà rendue à 1x resterait floue si la fenêtre passe sur un
    /// écran Retina (2x) sans que rien d'autre n'ait changé.
    texture_state: Option<(usize, u32, u32)>,
    /// Taille d'affichage (points logiques `egui`, PAS pixels de texture)
    /// de `texture` — nécessaire parce que la texture est désormais rendue
    /// à `zoom * pixels_per_point` pixels physiques pour rester nette sur
    /// écran Retina ; sans forcer explicitement la taille d'affichage,
    /// `egui::Image` afficherait la texture à sa taille en pixels
    /// interprétée comme des points, deux fois trop grande sur un écran 2x.
    texture_logical_size: Option<egui::Vec2>,
    error: Option<String>,
    /// Contenu du champ "Aller à la page" (Sprint 18) — texte libre plutôt
    /// que déjà parsé, pour permettre à l'utilisateur de taper sans que le
    /// champ ne se corrige/reformatte sous ses yeux à chaque frappe.
    goto_page_input: String,
    search_query: String,
    /// La ligne de recherche est masquée par défaut et ne prend de place
    /// dans la barre d'outils que quand elle sert (bouton "Rechercher" ou
    /// ⌘F) — évite qu'elle n'occupe une ligne entière en permanence.
    search_bar_open: bool,
    /// Index des pages (0-based) contenant `search_query`, dans l'ordre du
    /// document ; `None` tant qu'aucune recherche n'a été lancée.
    search_results: Option<Vec<usize>>,
    /// Position courante dans `search_results` pour "occurrence suivante".
    search_cursor: usize,
    /// Requête effectivement recherchée (fige la valeur de `search_query`
    /// au moment de `run_search`, pour que le surlignage ne change pas
    /// pendant que l'utilisateur retape dans le champ).
    highlighted_query: String,
    /// (page affichée, requête surlignée) pour laquelle `highlight_rects`
    /// est à jour — évite de refaire la recherche de position à chaque frame.
    highlight_state: Option<(usize, String)>,
    highlight_rects: Vec<pdf_app::MatchRect>,
    show_thumbnails: bool,
    thumbnails: HashMap<usize, egui::TextureHandle>,
    /// Ordre d'insertion des entrées de `thumbnails` (AUDIT_FIXES_2026-09-03.md
    /// #13) — sert à borner le cache en mémoire (`THUMBNAIL_CACHE_CAPACITY`) :
    /// sans virtualisation, `show_thumbnail_panel` ne demandait plus qu'une
    /// miniature par page réellement visible, mais rien n'évinçait jamais les
    /// anciennes une fois l'utilisateur passé à autre chose (défilement sur
    /// un document de plusieurs milliers de pages).
    thumbnail_order: std::collections::VecDeque<usize>,
    /// Pages cochées dans le panneau de miniatures (Sprint 19, manipulation
    /// de pages) — sert uniquement à "✂ Extraire la sélection…" ; vidé après
    /// toute édition (voir `invalidate_after_edit`) puisqu'une insertion,
    /// suppression ou déplacement de page rend les indices précédents
    /// périmés.
    thumbnail_selection: HashSet<usize>,
    show_outline: bool,
    continuous_scroll: bool,
    /// Textures du mode défilement continu, indépendantes de `texture`
    /// (mode page unique) : une par page déjà rastérisée à l'échelle
    /// courante. Vidées quand le zoom ou la densité de pixels de l'écran
    /// change (voir `page_textures_zoom_key`).
    ///
    /// Bornées (audit 2026-10-26 #17) : seules les pages visibles et
    /// `CONTINUOUS_CACHE_MARGIN` pages de part et d'autre sont gardées, dans
    /// la limite de `CONTINUOUS_CACHE_MAX_BYTES` (voir
    /// `continuous_pages_to_evict`).
    page_textures: HashMap<usize, egui::TextureHandle>,
    page_textures_zoom_key: Option<(u32, u32)>,
    /// `scale_key` attendu pour les pages du défilement continu au zoom
    /// courant : un résultat d'arrière-plan demandé à un autre zoom (arrivé
    /// après un changement de zoom) est ignoré plutôt qu'affiché flou.
    page_textures_scale_key: Option<u32>,
    /// Lignes visibles du défilement continu à la dernière frame où il a été
    /// affiché — sert à évincer `page_textures` et à ignorer les pages
    /// rastérisées entre-temps qui sont déjà sorties de la fenêtre gardée.
    continuous_visible_rows: Option<Range<usize>>,
    /// Page à faire défiler jusqu'à l'écran au prochain rendu du mode
    /// continu (navigation depuis la recherche/miniatures/signets/boutons) ;
    /// consommé (mis à `None`) une fois appliqué pour ne pas entraver le
    /// défilement manuel de l'utilisateur ensuite.
    scroll_to_page: Option<usize>,
    /// Page sur laquelle porte la sélection de texte courante — sert à
    /// l'invalider si l'utilisateur change de page sans avoir relâché de
    /// sélection (les indices de caractères n'ont de sens que par page).
    selection_page: Option<usize>,
    /// Indice de caractère où le glissement de sélection a commencé.
    selection_anchor: Option<usize>,
    /// Indice de caractère sous le pointeur pendant/après le glissement.
    selection_cursor: Option<usize>,
    selection_rects: Vec<pdf_app::MatchRect>,
    selection_text: String,
    /// Armé par le bouton "📝 Ajouter texte" (Sprint 20, #30) : le prochain
    /// simple clic (pas glissement) sur la page ouvre `text_modal` pour
    /// saisir le texte à ajouter à cet endroit, puis se désarme.
    add_text_mode: bool,
    /// Boîte de dialogue de saisie de texte actuellement ouverte (#30/#40),
    /// `None` si aucune — voir `TextInputModal`.
    text_modal: Option<TextInputModal>,
    /// Rectangle (espace page) en attente de confirmation pour un
    /// caviardage (`ROADMAP_IMPROVEMENT.md` §1.2) — `None` si aucune boîte
    /// de confirmation n'est ouverte. Distinct de `text_modal` : pas de
    /// texte à saisir, juste une confirmation avant une action destructive.
    redact_confirm: Option<[f64; 4]>,
    /// Annotations de la page courante (Sprint 20, #32) — recalculées à
    /// chaque changement de page/édition (voir `ensure_annotations`),
    /// affichées en contour cliquable pour la suppression.
    annotations: Vec<pdf_app::AnnotationInfo>,
    /// (page affichée) pour laquelle `annotations` est à jour — évite de
    /// rappeler `Session::annotations_on_current_page` à chaque frame.
    annotations_state: Option<usize>,
    /// Annotation actuellement sélectionnée dans le contour cliquable
    /// (#32) — un bouton "🗑 Supprimer l'annotation" apparaît tant qu'une
    /// sélection existe.
    selected_annotation: Option<usize>,
    /// Glissement en cours (déplacement ou redimensionnement par poignée) de
    /// `selected_annotation` (#32) — `None` hors glissement. Voir
    /// `handle_annotation_drag`.
    annotation_drag: Option<AnnotationDrag>,
    /// Rect "en direct" de l'annotation en cours de glissement, recalculé à
    /// chaque frame de `dragged()` sans toucher `pdf-edit` (aucun `EditOp`
    /// par frame) — seul `drag_stopped()` commet le rect final via
    /// `Session::set_annotation_rect_on_current_page`. `None` hors
    /// glissement, auquel cas `draw_annotation_outlines` retombe sur
    /// `annotations[i].rect`.
    annotation_drag_preview: Option<[f64; 4]>,
    /// Champs de formulaire texte de la page courante — recalculés à
    /// chaque changement de page/édition (voir `ensure_form_fields`, même
    /// schéma que `annotations`/`ensure_annotations`), affichés en contour
    /// cliquable pour ouvrir `text_modal` et saisir une nouvelle valeur.
    form_fields: Vec<pdf_edit::FormFieldInfo>,
    /// (page affichée) pour laquelle `form_fields` est à jour.
    form_fields_state: Option<usize>,
    /// Cases à cocher de la page courante (Sprint 52, #43 suite) — même
    /// schéma que `form_fields`/`ensure_form_fields`, mais un clic bascule
    /// directement l'état (pas de modale de saisie, contrairement au texte).
    checkbox_fields: Vec<pdf_edit::CheckboxFieldInfo>,
    /// (page affichée) pour laquelle `checkbox_fields` est à jour.
    checkbox_fields_state: Option<usize>,
    /// Groupes de boutons radio de la page courante (Sprint 53, #43 suite) —
    /// même schéma que `checkbox_fields`, un clic sur une option sélectionne
    /// directement (pas de modale).
    radio_groups: Vec<pdf_edit::RadioGroupInfo>,
    /// (page affichée) pour laquelle `radio_groups` est à jour.
    radio_groups_state: Option<usize>,
    /// Champs liste/menu déroulant de la page courante (Sprint 54, #43
    /// suite, dernier sous-cas) — contrairement à une case à cocher/un
    /// bouton radio, une seule zone cliquable par champ (pas une par
    /// option) : un clic ouvre `choice_field_popup` plutôt que de basculer
    /// directement un état.
    choice_fields: Vec<pdf_edit::ChoiceFieldInfo>,
    /// (page affichée) pour laquelle `choice_fields` est à jour.
    choice_fields_state: Option<usize>,
    /// Nom du champ liste/menu déroulant dont la fenêtre de sélection
    /// d'option est actuellement ouverte (`None` si aucune) — voir
    /// `handle_choice_field_click`/`show_choice_field_popup`.
    choice_field_popup: Option<String>,
    /// Fenêtre de réglage couleur/opacité ouverte par le bouton "🎨
    /// Style…" (#32, Sprint 55) — `None` si aucune. `annot_index` cible
    /// l'indice dans `self.annotations`, `color`/`opacity` sont éditées en
    /// direct dans la fenêtre puis appliquées via
    /// `Session::set_annotation_style_on_current_page`.
    annotation_style_popup: Option<AnnotationStylePopup>,
    /// Fenêtre de saisie de mot de passe ouverte par `open_path` (#50,
    /// Sprint 58) — `None` si aucune. Voir `PasswordPrompt`.
    password_prompt: Option<PasswordPrompt>,
    /// Mot de passe utilisateur avec lequel le document de cet onglet a été
    /// ouvert (vide sinon) — à retransmettre au thread de rendu en
    /// arrière-plan, qui reparse les octets chiffrés d'origine (audit
    /// 2026-10-26 #31). Effacé (mis à zéro) à l'ouverture d'un autre fichier
    /// et à la destruction de l'onglet.
    document_password: Vec<u8>,
    /// Échec d'ouverture du document par le thread de rendu en arrière-plan
    /// (audit 2026-10-26 #31) — affiché dans le panneau de miniatures et en
    /// défilement continu au lieu de les laisser vides sans explication.
    background_error: Option<String>,
    /// Dernier décalage de défilement connu de la `ScrollArea` de la page
    /// unique (Sprint 21, #9 — pincement centré sur le curseur) — mis à jour
    /// à chaque frame depuis `ScrollAreaOutput::state.offset`, réutilisé au
    /// prochain pincement pour calculer le nouveau décalage sans dépendre
    /// d'un accès direct à l'état interne de `ScrollArea`.
    last_scroll_offset: egui::Vec2,
    /// Rectangle écran de la zone de défilement à la frame précédente — sert
    /// à convertir la position du curseur en coordonnées locales à la zone,
    /// avec un décalage d'une frame (imperceptible, la taille de la fenêtre
    /// ne change pas à chaque frame).
    last_scroll_viewport: Option<egui::Rect>,
    /// Décalage à appliquer à la `ScrollArea` à la prochaine frame (calculé
    /// par un pincement, consommé par `ScrollArea::scroll_offset` avant le
    /// prochain rendu).
    pending_scroll_offset: Option<egui::Vec2>,
    /// Thread de rendu en arrière-plan (Sprint 21, #20) — miniatures et
    /// pages du défilement continu, voir `render_worker`. Un par onglet :
    /// chaque `DocumentTab` a son propre document, indépendant des autres.
    render_worker: RenderWorker,
    /// Incrémenté à l'ouverture d'un fichier et après chaque édition (voir
    /// `refresh_render_worker_document`) : les résultats du thread
    /// d'arrière-plan portant une autre génération sont ignorés
    /// (`drain_background_renders`), et les requêtes déjà envoyées pour
    /// l'ancienne génération n'écrasent jamais un résultat plus récent.
    render_generation: u64,
    /// `(kind, page_index, scale_key)` déjà envoyés à `render_worker` pour
    /// `render_generation` — évite de renvoyer la même requête à chaque
    /// frame tant que le résultat n'est pas encore arrivé. Vidé à chaque
    /// nouvelle génération (voir `refresh_render_worker_document`).
    background_requested: HashSet<(RenderKind, usize, u32)>,
    /// `Device`/`Queue` partagés avec le renderer `wgpu` d'eframe (voir
    /// `main`) — `None` si le backend `glow` a été sélectionné ou si aucun
    /// adaptateur `wgpu` n'était disponible au démarrage. Cloné depuis
    /// `ViewerApp::gpu` à la création de l'onglet (voir `ViewerApp::open_new_tab`) :
    /// `GpuRenderer` ne fait que partager des `Arc`, un clone est donc bon
    /// marché.
    gpu: Option<pdf_render_gpu::GpuRenderer>,
}

impl Drop for DocumentTab {
    fn drop(&mut self) {
        // Ne laisse pas traîner le mot de passe en mémoire libérée.
        self.document_password.fill(0);
    }
}

impl DocumentTab {
    fn new(initial_path: Option<PathBuf>, gpu: Option<pdf_render_gpu::GpuRenderer>) -> Self {
        let mut tab = Self {
            session: None,
            gpu,
            zoom: 1.0,
            fit_width_requested: false,
            fit_page_requested: false,
            texture: None,
            texture_state: None,
            texture_logical_size: None,
            error: None,
            goto_page_input: String::new(),
            search_query: String::new(),
            search_bar_open: false,
            search_results: None,
            search_cursor: 0,
            highlighted_query: String::new(),
            highlight_state: None,
            highlight_rects: Vec::new(),
            show_thumbnails: false,
            thumbnails: HashMap::new(),
            thumbnail_order: std::collections::VecDeque::new(),
            thumbnail_selection: HashSet::new(),
            show_outline: false,
            continuous_scroll: false,
            page_textures: HashMap::new(),
            page_textures_zoom_key: None,
            page_textures_scale_key: None,
            continuous_visible_rows: None,
            scroll_to_page: None,
            selection_page: None,
            selection_anchor: None,
            selection_cursor: None,
            selection_rects: Vec::new(),
            selection_text: String::new(),
            add_text_mode: false,
            text_modal: None,
            redact_confirm: None,
            annotations: Vec::new(),
            annotations_state: None,
            selected_annotation: None,
            annotation_drag: None,
            annotation_drag_preview: None,
            form_fields: Vec::new(),
            form_fields_state: None,
            checkbox_fields: Vec::new(),
            checkbox_fields_state: None,
            radio_groups: Vec::new(),
            radio_groups_state: None,
            choice_fields: Vec::new(),
            choice_fields_state: None,
            choice_field_popup: None,
            annotation_style_popup: None,
            password_prompt: None,
            last_scroll_offset: egui::Vec2::ZERO,
            last_scroll_viewport: None,
            pending_scroll_offset: None,
            document_password: Vec::new(),
            background_error: None,
            render_worker: RenderWorker::spawn(),
            render_generation: 0,
            background_requested: HashSet::new(),
        };
        if let Some(p) = initial_path {
            tab.open_path(p);
        }
        tab
    }

    /// Titre affiché dans la barre d'onglets (`ViewerApp::update`) — le nom
    /// de fichier du document ouvert, ou un intitulé générique pour un
    /// onglet encore vide (juste après "Fermer l'onglet" sur le dernier
    /// onglet restant, voir `ViewerApp::close_tab`).
    fn title(&self) -> String {
        let name = match &self.session {
            Some(session) => session
                .path()
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "Document".to_string()),
            None => return "Nouvel onglet".to_string(),
        };
        // Convention macOS : un point avant le nom signale des modifications
        // non enregistrées (AUDIT_FIXES_2026-09-03.md #8) — le même signal
        // que le point dans le bouton rouge de fermeture d'une vraie fenêtre
        // native, ici sur l'onglet puisque cette app n'a qu'une fenêtre.
        if self.is_dirty() {
            format!("• {name}")
        } else {
            name
        }
    }

    /// Vrai s'il y a des éditions non enregistrées dans cet onglet — voir
    /// `pdf_app::Session::is_dirty`. `false` pour un onglet vide (pas encore
    /// de document ouvert).
    fn is_dirty(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.is_dirty())
    }

    fn open_path(&mut self, path: PathBuf) {
        self.error = None;
        self.texture = None;
        self.texture_state = None;
        self.texture_logical_size = None;
        self.search_results = None;
        self.search_cursor = 0;
        self.highlighted_query.clear();
        self.highlight_state = None;
        self.highlight_rects.clear();
        self.thumbnails.clear();
        self.thumbnail_order.clear();
        self.thumbnail_selection.clear();
        self.page_textures.clear();
        self.page_textures_zoom_key = None;
        self.page_textures_scale_key = None;
        self.continuous_visible_rows = None;
        self.document_password.fill(0);
        self.document_password.clear();
        self.background_error = None;
        self.scroll_to_page = None;
        self.selection_page = None;
        self.selection_anchor = None;
        self.selection_cursor = None;
        self.selection_rects.clear();
        self.selection_text.clear();
        self.add_text_mode = false;
        self.text_modal = None;
        self.annotations.clear();
        self.annotations_state = None;
        self.selected_annotation = None;
        self.annotation_drag = None;
        self.annotation_drag_preview = None;
        self.annotation_style_popup = None;
        self.password_prompt = None;
        self.last_scroll_offset = egui::Vec2::ZERO;
        self.last_scroll_viewport = None;
        self.pending_scroll_offset = None;

        match Session::open(path.clone()) {
            Ok(mut session) => {
                if let Some(gpu) = &self.gpu {
                    session.set_gpu_renderer(gpu.clone());
                }
                self.session = Some(session);
                self.refresh_render_worker_document();
            }
            // Mot de passe vide implicite refusé : le document a
            // probablement un vrai mot de passe utilisateur (Sprint 58,
            // #50) — propose une fenêtre de saisie plutôt qu'un message
            // d'erreur définitif, `self.session` reste `None` tant que
            // l'utilisateur n'a pas entré le bon mot de passe ou annulé.
            Err(pdf_app::SessionOpenError::IncorrectPassword) => {
                self.password_prompt = Some(PasswordPrompt {
                    path,
                    input: String::new(),
                    error: None,
                });
                self.session = None;
            }
            Err(e) => {
                self.error = Some(format!("Impossible d'ouvrir le fichier : {e}"));
                self.session = None;
            }
        }
    }

    /// "Fichier > Exporter une copie…" (`⇧⌘S`) : copie le fichier
    /// actuellement ouvert **sur disque** vers un nouvel emplacement choisi
    /// via `NSSavePanel` (`rfd`) — une copie brute du fichier d'origine, pas
    /// des modifications en attente dans la session d'édition (utiliser
    /// "Enregistrer", `⌘S`, pour celles-ci — voir `save_in_place`). Voir
    /// `pdf_app::Session::export_copy_to` : écriture atomique, et refus de
    /// copier le fichier sur lui-même (audit 2026-10-26 #15).
    fn export_copy_as(&mut self) {
        let Some(session) = &self.session else {
            self.error = Some("Aucun document ouvert à exporter.".to_string());
            return;
        };
        let source = session.path().to_path_buf();
        let default_name = source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "document.pdf".to_string());
        if let Some(dest) = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .set_file_name(&default_name)
            .save_file()
        {
            if let Err(e) = session.export_copy_to(&dest) {
                self.error = Some(format!("Échec de l'export : {e}"));
            }
        }
    }

    /// "🗜 Optimiser et enregistrer sous…" (Sprint 22, #45 — jusqu'ici
    /// seulement accessible via `pdf-cli optimize`) : reconstruit le
    /// document en ne gardant que les objets atteignables
    /// (`Session::export_optimized`, garbage collector par reconstruction —
    /// nettoie en particulier les objets orphelins laissés par `undo`) et
    /// écrit le résultat vers un nouvel emplacement choisi via `NSSavePanel`.
    /// N'écrase jamais le fichier ouvert : c'est délibérément un "enregistrer
    /// sous", pas un "enregistrer" (l'optimisation réécrit tout le fichier,
    /// contrairement à la sauvegarde incrémentale habituelle).
    fn export_optimized_dialog(&mut self) {
        let Some(session) = &self.session else {
            self.error = Some("Aucun document ouvert à optimiser.".to_string());
            return;
        };
        let bytes = match session.export_optimized() {
            Ok(bytes) => bytes,
            Err(e) => {
                self.error = Some(format!("Échec de l'optimisation : {e}"));
                return;
            }
        };
        let default_name = session
            .path()
            .file_stem()
            .map(|n| format!("{}-optimise.pdf", n.to_string_lossy()))
            .unwrap_or_else(|| "document-optimise.pdf".to_string());
        if let Some(dest) = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .set_file_name(&default_name)
            .save_file()
        {
            let written = session
                .check_export_destination(&dest)
                .and_then(|()| pdf_core::write_atomic(&dest, &bytes).map_err(|e| e.to_string()));
            if let Err(e) = written {
                self.error = Some(format!("Échec de l'export optimisé : {e}"));
            }
        }
    }

    /// Exporte le texte de tout le document vers un fichier `.txt` choisi via
    /// `NSSavePanel` (`rfd`) — Sprint 18. Réutilise `Session::extract_all_text`
    /// (une page par section séparée par un saut de page), pas de nouvelle
    /// extraction : le texte de chaque page est déjà mis en cache par
    /// `pdf-app` dès qu'il a été vu une première fois (recherche, affichage).
    fn export_text_dialog(&mut self) {
        let Some(session) = &self.session else {
            self.error = Some("Aucun document ouvert à exporter.".to_string());
            return;
        };
        let text = match session.extract_all_text() {
            Ok(text) => text,
            Err(e) => {
                self.error = Some(format!("Échec de l'extraction du texte : {e}"));
                return;
            }
        };
        let default_name = session
            .path()
            .file_stem()
            .map(|n| format!("{}.txt", n.to_string_lossy()))
            .unwrap_or_else(|| "document.txt".to_string());
        if let Some(dest) = rfd::FileDialog::new()
            .add_filter("Texte", &["txt"])
            .set_file_name(&default_name)
            .save_file()
        {
            if let Err(e) = pdf_core::write_atomic(&dest, text.as_bytes()) {
                self.error = Some(format!("Échec de l'export du texte : {e}"));
            }
        }
    }

    /// "Fichier > Enregistrer" (`⌘S`, Sprints 13-17) : écrit les
    /// modifications en attente (annotations, formulaires, pages...) dans le
    /// fichier réellement ouvert, par sauvegarde incrémentale
    /// (`pdf_app::Session::save_edits_in_place`).
    fn save_in_place(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        if let Err(e) = session.save_edits_in_place() {
            self.error = Some(format!("Échec de l'enregistrement : {e}"));
        }
    }

    /// "Fichier > Imprimer…" (`⌘P`, Sprint 21, #48) : écrit le document
    /// courant (éditions en attente incluses) dans un fichier temporaire et
    /// le confie à Aperçu via AppleScript (`osascript`) — donne gratuitement
    /// l'aperçu et la sélection de pages du système, sans construire un
    /// pipeline `NSPrintOperation` maison (cette app n'a pas de vraie
    /// `NSView` de contenu, tout passe par une texture `egui`/`wgpu`).
    ///
    /// Audit 2026-10-26 #29 : nom unique pour tout le processus (compteur
    /// global, plus par onglet) et création exclusive (`create_new`), donc
    /// deux impressions ne s'écrasent jamais ; les fichiers de plus de
    /// `PRINT_TEMP_MAX_AGE` sont supprimés à chaque impression et au
    /// démarrage ; le chemin est échappé dans le littéral AppleScript, et le
    /// processus `osascript` est attendu (pas de zombie).
    fn print_document(&mut self) {
        let Some(session) = &self.session else {
            self.error = Some("Aucun document ouvert à imprimer.".to_string());
            return;
        };
        let bytes = match session.current_bytes() {
            Ok(bytes) => bytes,
            Err(e) => {
                self.error = Some(format!("Impossible de préparer l'impression : {e}"));
                return;
            }
        };
        let dir = print_temp_dir();
        prune_print_temp_files(&dir, SystemTime::now(), PRINT_TEMP_MAX_AGE);
        let temp_path = match write_print_temp_file(&dir, &bytes) {
            Ok(path) => path,
            Err(e) => {
                self.error = Some(format!("Impossible de préparer l'impression : {e}"));
                return;
            }
        };
        let path_literal = applescript_string_literal(&temp_path.display().to_string());
        let script = format!(
            "tell application \"Preview\"\n\
             activate\n\
             open POSIX file {path_literal}\n\
             print (POSIX file {path_literal}) with properties {{print dialog:true}}\n\
             end tell"
        );
        match std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .spawn()
        {
            Ok(mut child) => {
                // Récolte le processus quand il se termine, sans bloquer
                // l'UI (le dialogue d'impression d'Aperçu peut rester
                // ouvert longtemps).
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            Err(e) => {
                let _ = std::fs::remove_file(&temp_path);
                self.error = Some(format!("Impossible de lancer l'impression : {e}"));
            }
        }
    }

    /// Défait la dernière opération d'édition et invalide tout ce qui
    /// dépend du contenu de la page (texture affichée, miniatures,
    /// surlignage de recherche).
    fn undo_edit(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        match session.undo_edit() {
            Ok(true) => self.invalidate_after_edit(),
            Ok(false) => {}
            Err(e) => self.error = Some(format!("Impossible d'annuler : {e}")),
        }
    }

    fn redo_edit(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        match session.redo_edit() {
            Ok(true) => self.invalidate_after_edit(),
            Ok(false) => {}
            Err(e) => self.error = Some(format!("Impossible de rétablir : {e}")),
        }
    }

    /// Surligne la sélection de texte courante (`self.selection_rects`) —
    /// un seul rectangle `/Highlight` couvrant leur boîte englobante plutôt
    /// qu'un par ligne, plus simple et suffisant pour une sélection sur une
    /// seule page (voir la limitation connue : pas de sélection en mode
    /// défilement continu).
    fn highlight_selection(&mut self) {
        let Some(rect) = self.selection_bbox() else {
            return;
        };
        let Some(session) = &mut self.session else {
            return;
        };
        match session.add_highlight_on_current_page(rect, (1.0, 1.0, 0.0)) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible de surligner : {e}")),
        }
    }

    /// Souligne la sélection de texte courante (Sprint 20, #26).
    fn underline_selection(&mut self) {
        let Some(rect) = self.selection_bbox() else {
            return;
        };
        let Some(session) = &mut self.session else {
            return;
        };
        match session.add_underline_on_current_page(rect, (1.0, 0.0, 0.0)) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible de souligner : {e}")),
        }
    }

    /// Barre la sélection de texte courante (Sprint 20, #26).
    fn strikeout_selection(&mut self) {
        let Some(rect) = self.selection_bbox() else {
            return;
        };
        let Some(session) = &mut self.session else {
            return;
        };
        match session.add_strikeout_on_current_page(rect, (1.0, 0.0, 0.0)) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible de barrer : {e}")),
        }
    }

    /// Boîte englobante (espace page PDF) de `self.selection_rects` — partagé
    /// par le surlignage, le soulignement et le barré, qui n'ont besoin que
    /// d'un seul rectangle couvrant la sélection plutôt que d'un par ligne
    /// (voir la limitation connue : pas de sélection en mode défilement
    /// continu, donc toujours une seule page).
    fn selection_bbox(&self) -> Option<[f64; 4]> {
        if self.selection_rects.is_empty() {
            return None;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for rect in &self.selection_rects {
            x0 = x0.min(rect.x0);
            y0 = y0.min(rect.y0);
            x1 = x1.max(rect.x1);
            y1 = y1.max(rect.y1);
        }
        Some([x0, y0, x1, y1])
    }

    /// Ouvre la confirmation de caviardage (`ROADMAP_IMPROVEMENT.md` §1.2)
    /// pour la sélection de texte courante — action destructive, jamais
    /// appliquée directement sans confirmation explicite (voir
    /// `perform_redact`, appelé par le bouton "Confirmer" de cette boîte).
    fn open_redact_confirm(&mut self) {
        let Some(rect) = self.selection_bbox() else {
            return;
        };
        self.redact_confirm = Some(rect);
    }

    /// Applique le caviardage confirmé par `redact_confirm` (voir
    /// `pdf_app::Session::redact_on_current_page`) et ferme la boîte de
    /// confirmation.
    fn perform_redact(&mut self, rect: [f64; 4]) {
        self.redact_confirm = None;
        let Some(session) = &mut self.session else {
            return;
        };
        match session.redact_on_current_page(rect) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible de caviarder : {e}")),
        }
    }

    /// Ouvre la boîte de dialogue de saisie pour remplacer (superposition,
    /// #40) la sélection de texte courante par un nouveau texte — préremplit
    /// le champ avec le texte actuellement sélectionné, à éditer sur place.
    fn open_replace_text_modal(&mut self) {
        let Some(rect) = self.selection_bbox() else {
            return;
        };
        self.text_modal = Some(TextInputModal {
            action: PendingTextAction::ReplaceText { rect },
            input: self.selection_text.clone(),
        });
    }

    /// Confirme `self.text_modal` (bouton "OK"/`Enter`) : ajoute le texte
    /// libre (#30) ou remplace le texte de la sélection (#40) selon
    /// `PendingTextAction`, puis ferme la boîte de dialogue.
    fn confirm_text_modal(&mut self) {
        let Some(modal) = self.text_modal.take() else {
            return;
        };
        if modal.input.trim().is_empty() {
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        let result = match modal.action {
            PendingTextAction::AddFreeText { rect } => session.add_free_text_on_current_page(
                rect,
                &modal.input,
                DEFAULT_TEXT_FONT_SIZE,
                (0.0, 0.0, 0.0),
            ),
            PendingTextAction::ReplaceText { rect } => session.replace_text_on_current_page(
                rect,
                &modal.input,
                DEFAULT_TEXT_FONT_SIZE,
                (0.0, 0.0, 0.0),
                (1.0, 1.0, 1.0),
            ),
            PendingTextAction::FillForm { ref field_name } => {
                session.set_form_field_value_on_current_page(field_name, &modal.input)
            }
        };
        match result {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible d'appliquer le texte : {e}")),
        }
    }

    /// Recalcule `self.annotations` si la page affichée a changé depuis le
    /// dernier appel (Sprint 20, #32) — même schéma que `ensure_highlights`.
    fn ensure_annotations(&mut self) {
        let Some(session) = &self.session else {
            self.annotations.clear();
            return;
        };
        let page_index = session.page_index();
        if self.annotations_state == Some(page_index) {
            return;
        }
        self.annotations = session.annotations_on_current_page().unwrap_or_default();
        self.annotations_state = Some(page_index);
    }

    /// Recalcule `self.form_fields` si la page affichée a changé depuis le
    /// dernier appel — même schéma que `ensure_annotations`.
    fn ensure_form_fields(&mut self) {
        let Some(session) = &self.session else {
            self.form_fields.clear();
            return;
        };
        let page_index = session.page_index();
        if self.form_fields_state == Some(page_index) {
            return;
        }
        self.form_fields = session.form_fields_on_current_page().unwrap_or_default();
        self.form_fields_state = Some(page_index);
    }

    /// Recalcule `self.checkbox_fields` si la page affichée a changé depuis
    /// le dernier appel — même schéma que `ensure_form_fields` (Sprint 52).
    fn ensure_checkbox_fields(&mut self) {
        let Some(session) = &self.session else {
            self.checkbox_fields.clear();
            return;
        };
        let page_index = session.page_index();
        if self.checkbox_fields_state == Some(page_index) {
            return;
        }
        self.checkbox_fields = session
            .checkbox_fields_on_current_page()
            .unwrap_or_default();
        self.checkbox_fields_state = Some(page_index);
    }

    /// Bascule (coché <-> décoché) la case de `self.checkbox_fields` dont le
    /// rect contient le prochain simple clic sur la page (Sprint 52, #43
    /// suite) — contrairement à un champ texte, pas de modale de saisie :
    /// l'action est immédiate. Renvoie `true` si le clic est tombé dans une
    /// case (consommé), pour que l'appelant ne le traite pas aussi comme une
    /// sélection/un clic d'annotation.
    fn handle_checkbox_field_click(
        &mut self,
        response: &egui::Response,
        media_box: [f64; 4],
        scale: f64,
    ) -> bool {
        if !response.clicked() {
            return false;
        }
        let Some(pos) = response.interact_pointer_pos() else {
            return false;
        };
        let (px, py) = screen_to_page(pos, response.rect, media_box, scale);
        let Some(field) = self
            .checkbox_fields
            .iter()
            .find(|f| px >= f.rect[0] && px <= f.rect[2] && py >= f.rect[1] && py <= f.rect[3])
        else {
            return false;
        };
        let name = field.name.clone();
        let new_checked = !field.checked;
        let Some(session) = &mut self.session else {
            return true;
        };
        match session.set_checkbox_field_value_on_current_page(&name, new_checked) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible de cocher/décocher le champ : {e}")),
        }
        true
    }

    /// Recalcule `self.radio_groups` si la page affichée a changé depuis le
    /// dernier appel — même schéma que `ensure_checkbox_fields` (Sprint 53).
    fn ensure_radio_groups(&mut self) {
        let Some(session) = &self.session else {
            self.radio_groups.clear();
            return;
        };
        let page_index = session.page_index();
        if self.radio_groups_state == Some(page_index) {
            return;
        }
        self.radio_groups = session.radio_groups_on_current_page().unwrap_or_default();
        self.radio_groups_state = Some(page_index);
    }

    /// Sélectionne l'option de `self.radio_groups` dont le rect contient le
    /// prochain simple clic sur la page (Sprint 53, #43 suite) — même schéma
    /// que `handle_checkbox_field_click`, mais bascule une option parmi
    /// plusieurs plutôt que coché/décoché.
    fn handle_radio_group_click(
        &mut self,
        response: &egui::Response,
        media_box: [f64; 4],
        scale: f64,
    ) -> bool {
        if !response.clicked() {
            return false;
        }
        let Some(pos) = response.interact_pointer_pos() else {
            return false;
        };
        let (px, py) = screen_to_page(pos, response.rect, media_box, scale);
        let hit = self.radio_groups.iter().find_map(|group| {
            group
                .options
                .iter()
                .position(|o| {
                    px >= o.rect[0] && px <= o.rect[2] && py >= o.rect[1] && py <= o.rect[3]
                })
                .map(|option_index| (group.name.clone(), option_index))
        });
        let Some((name, option_index)) = hit else {
            return false;
        };
        let Some(session) = &mut self.session else {
            return true;
        };
        match session.set_radio_group_value_on_current_page(&name, option_index) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible de sélectionner l'option : {e}")),
        }
        true
    }

    /// Recalcule `self.choice_fields` si la page affichée a changé depuis le
    /// dernier appel — même schéma que `ensure_radio_groups` (Sprint 54).
    fn ensure_choice_fields(&mut self) {
        let Some(session) = &self.session else {
            self.choice_fields.clear();
            return;
        };
        let page_index = session.page_index();
        if self.choice_fields_state == Some(page_index) {
            return;
        }
        self.choice_fields = session.choice_fields_on_current_page().unwrap_or_default();
        self.choice_fields_state = Some(page_index);
    }

    /// Ouvre `self.choice_field_popup` pour le champ de `self.choice_fields`
    /// dont le rect contient le prochain simple clic sur la page (Sprint 54,
    /// #43 suite) — contrairement à une case à cocher/un bouton radio,
    /// une seule zone cliquable par champ propose une liste d'options
    /// plutôt que de basculer directement un état (voir
    /// `show_choice_field_popup`).
    fn handle_choice_field_click(
        &mut self,
        response: &egui::Response,
        media_box: [f64; 4],
        scale: f64,
    ) -> bool {
        if !response.clicked() {
            return false;
        }
        let Some(pos) = response.interact_pointer_pos() else {
            return false;
        };
        let (px, py) = screen_to_page(pos, response.rect, media_box, scale);
        let Some(field) = self
            .choice_fields
            .iter()
            .find(|f| px >= f.rect[0] && px <= f.rect[2] && py >= f.rect[1] && py <= f.rect[3])
        else {
            return false;
        };
        self.choice_field_popup = Some(field.name.clone());
        true
    }

    /// Affiche la fenêtre de sélection d'option ouverte par
    /// `handle_choice_field_click` (Sprint 54, #43 suite), le cas échéant —
    /// une option par bouton, cliquer une la sélectionne immédiatement et
    /// ferme la fenêtre (pas de bouton "Valider" séparé).
    fn show_choice_field_popup(&mut self, ctx: &egui::Context) {
        let Some(field_name) = self.choice_field_popup.clone() else {
            return;
        };
        let Some(field) = self
            .choice_fields
            .iter()
            .find(|f| f.name == field_name)
            .cloned()
        else {
            self.choice_field_popup = None;
            return;
        };

        let mut close = false;
        let mut chosen: Option<usize> = None;
        egui::Window::new(format!("Choisir : {field_name}"))
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                for (index, option) in field.options.iter().enumerate() {
                    let selected = field.selected_index == Some(index);
                    if ui.selectable_label(selected, option).clicked() {
                        chosen = Some(index);
                    }
                }
                ui.separator();
                if ui.button("Annuler").clicked() {
                    close = true;
                }
            });

        if let Some(option_index) = chosen {
            if let Some(session) = &mut self.session {
                match session.set_choice_field_value_on_current_page(&field_name, option_index) {
                    Ok(()) => self.invalidate_after_edit(),
                    Err(e) => {
                        self.error = Some(format!("Impossible de sélectionner l'option : {e}"))
                    }
                }
            }
            close = true;
        }
        if close {
            self.choice_field_popup = None;
        }
    }

    /// Supprime l'annotation actuellement sélectionnée (`self.selected_annotation`,
    /// bouton "🗑 Supprimer l'annotation", #32).
    fn delete_selected_annotation(&mut self) {
        let Some(index) = self.selected_annotation.take() else {
            return;
        };
        let Some(session) = &mut self.session else {
            return;
        };
        match session.remove_annotation_on_current_page(index) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible de supprimer l'annotation : {e}")),
        }
    }

    /// Ouvre `self.annotation_style_popup` pour l'annotation `annot_index`
    /// (bouton "🎨 Style…", #32, Sprint 55) — préremplie avec sa couleur
    /// actuelle (`AnnotationInfo::color`, blanc par défaut si absente) et
    /// une opacité de 1.0 (voir la doc de `AnnotationStylePopup` sur
    /// pourquoi l'opacité n'est pas préremplie depuis le fichier).
    fn open_annotation_style_popup(&mut self, annot_index: usize) {
        let color = self
            .annotations
            .iter()
            .find(|a| a.index == annot_index)
            .and_then(|a| a.color)
            .map(|(r, g, b)| [r, g, b])
            .unwrap_or([1.0, 1.0, 1.0]);
        self.annotation_style_popup = Some(AnnotationStylePopup {
            annot_index,
            color,
            opacity: 1.0,
        });
    }

    /// Affiche la fenêtre ouverte par `open_annotation_style_popup`, le cas
    /// échéant — un sélecteur de couleur (`egui::color_picker`) et un
    /// curseur d'opacité, appliqués immédiatement à chaque changement (pas
    /// de bouton "Appliquer" séparé, cohérent avec le reste de #32 qui
    /// évite les allers-retours).
    fn show_annotation_style_popup(&mut self, ctx: &egui::Context) {
        let Some(popup) = &mut self.annotation_style_popup else {
            return;
        };
        let mut close = false;
        let mut apply = false;
        let (annot_index, mut color, mut opacity) = (popup.annot_index, popup.color, popup.opacity);
        egui::Window::new("Style de l'annotation")
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Couleur :");
                    if egui::color_picker::color_edit_button_rgb(ui, &mut color).changed() {
                        apply = true;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Opacité :");
                    if ui
                        .add(egui::Slider::new(&mut opacity, 0.05..=1.0))
                        .changed()
                    {
                        apply = true;
                    }
                });
                ui.separator();
                if ui.button("Fermer").clicked() {
                    close = true;
                }
            });

        if let Some(popup) = &mut self.annotation_style_popup {
            popup.color = color;
            popup.opacity = opacity;
        }
        if apply {
            let Some(session) = &mut self.session else {
                return;
            };
            let rgb = (color[0], color[1], color[2]);
            if let Err(e) =
                session.set_annotation_style_on_current_page(annot_index, rgb, opacity as f64)
            {
                self.error = Some(format!("Impossible de changer le style : {e}"));
            } else {
                // `invalidate_after_edit` efface `annotation_style_popup` et
                // `selected_annotation` (comme après n'importe quelle
                // édition) — on les rouvre/reséectionne immédiatement pour
                // que l'utilisateur puisse continuer à ajuster sans
                // recliquer l'annotation.
                self.invalidate_after_edit();
                self.selected_annotation = Some(annot_index);
                self.annotation_style_popup = Some(AnnotationStylePopup {
                    annot_index,
                    color,
                    opacity,
                });
            }
        }
        if close {
            self.annotation_style_popup = None;
        }
    }

    /// Affiche la fenêtre de saisie de mot de passe ouverte par `open_path`
    /// (#50, Sprint 58), le cas échéant — un champ masqué (`password(true)`)
    /// et deux boutons : "Ouvrir" rappelle `Session::open_with_password`
    /// avec le mot de passe saisi (nouvel échec : message affiché **dans**
    /// la fenêtre, qui reste ouverte pour un nouvel essai, contrairement à
    /// `self.error` qui la fermerait) ; "Annuler" referme la fenêtre sans
    /// ouvrir de document, l'onglet reste vide.
    fn show_password_prompt(&mut self, ctx: &egui::Context) {
        let Some(prompt) = &mut self.password_prompt else {
            return;
        };
        let mut input = prompt.input.clone();
        let error = prompt.error.clone();
        let path = prompt.path.clone();

        let mut submit = false;
        let mut cancel = false;
        egui::Window::new("Mot de passe requis")
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(format!(
                    "Ce document ({}) est protégé par un mot de passe.",
                    path.file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "document.pdf".to_string())
                ));
                let response = ui.add(
                    egui::TextEdit::singleline(&mut input)
                        .password(true)
                        .hint_text("Mot de passe"),
                );
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
                if let Some(error) = &error {
                    ui.colored_label(egui::Color32::from_rgb(200, 60, 60), error);
                }
                ui.horizontal(|ui| {
                    if ui.button("Ouvrir").clicked() {
                        submit = true;
                    }
                    if ui.button("Annuler").clicked() {
                        cancel = true;
                    }
                });
            });

        if let Some(prompt) = &mut self.password_prompt {
            prompt.input = input.clone();
        }

        if submit {
            self.submit_password(&path, &input);
        }
        if cancel {
            self.password_prompt = None;
        }
    }

    /// Bouton "Ouvrir" de `show_password_prompt` : rouvre `path` avec
    /// `input` comme mot de passe utilisateur.
    fn submit_password(&mut self, path: &Path, input: &str) {
        match Session::open_with_password(path, input.as_bytes()) {
            Ok(mut session) => {
                if let Some(gpu) = &self.gpu {
                    session.set_gpu_renderer(gpu.clone());
                }
                self.session = Some(session);
                self.password_prompt = None;
                // Audit 2026-10-26 #31 : le thread de rendu en
                // arrière-plan reparse les octets chiffrés et a besoin
                // du même mot de passe.
                self.document_password.fill(0);
                self.document_password = input.as_bytes().to_vec();
                self.refresh_render_worker_document();
            }
            Err(pdf_app::SessionOpenError::IncorrectPassword) => {
                if let Some(prompt) = &mut self.password_prompt {
                    prompt.error = Some("Mot de passe incorrect.".to_string());
                }
            }
            Err(e) => {
                self.error = Some(format!("Impossible d'ouvrir le fichier : {e}"));
                self.password_prompt = None;
            }
        }
    }

    /// Insère une page blanche à `at_index` (bouton "＋ Page", panneau
    /// miniatures, Sprint 19).
    fn insert_blank_page(&mut self, at_index: usize) {
        let Some(session) = &mut self.session else {
            return;
        };
        match session.insert_blank_page_at(at_index) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible d'insérer la page : {e}")),
        }
    }

    /// Ouvre un sélecteur de fichier JPEG et l'insère comme nouvelle page à
    /// `at_index` (bouton "🖼 Image…", Sprint 19 — voir la limitation connue
    /// de `pdf_edit::EditSession::insert_image_page` : JPEG seulement).
    fn insert_image_page_dialog(&mut self, at_index: usize) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("JPEG", &["jpg", "jpeg"])
            .pick_file()
        else {
            return;
        };
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => {
                self.error = Some(format!("Impossible de lire l'image : {e}"));
                return;
            }
        };
        let Some(session) = &mut self.session else {
            return;
        };
        match session.insert_image_page_at(at_index, &bytes) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible d'insérer l'image : {e}")),
        }
    }

    /// Supprime la page `index` (bouton 🗑 par miniature, Sprint 19).
    fn delete_page(&mut self, index: usize) {
        let Some(session) = &mut self.session else {
            return;
        };
        match session.delete_page_at(index) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible de supprimer la page : {e}")),
        }
    }

    /// Pivote la page `index` de 90° (bouton ↻ par miniature, Sprint 19) —
    /// rotation persistée (`/Rotate`), distincte d'une rotation de vue.
    fn rotate_page(&mut self, index: usize) {
        let Some(session) = &mut self.session else {
            return;
        };
        match session.rotate_page_at(index, 90) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible de pivoter la page : {e}")),
        }
    }

    /// Déplace la page `from` vers la position `to` (glisser-déposer des
    /// miniatures, Sprint 19).
    fn move_page(&mut self, from: usize, to: usize) {
        let Some(session) = &mut self.session else {
            return;
        };
        match session.move_page(from, to) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible de déplacer la page : {e}")),
        }
    }

    /// Ouvre un sélecteur de fichier PDF et le fusionne à la fin du document
    /// courant (bouton "📎 PDF…", Sprint 19).
    fn merge_pdf_dialog(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .pick_file()
        else {
            return;
        };
        let Some(session) = &mut self.session else {
            return;
        };
        match session.merge_document_from_path(&path) {
            Ok(()) => self.invalidate_after_edit(),
            Err(e) => self.error = Some(format!("Impossible de fusionner le PDF : {e}")),
        }
    }

    /// Extrait les pages cochées (`self.thumbnail_selection`) vers un
    /// nouveau fichier autonome choisi via `NSSavePanel` (bouton
    /// "✂ Extraire…", Sprint 19) — ne modifie pas la session en cours.
    fn extract_selection_dialog(&mut self) {
        if self.thumbnail_selection.is_empty() {
            return;
        }
        let Some(session) = &self.session else {
            return;
        };
        let mut indices: Vec<usize> = self.thumbnail_selection.iter().copied().collect();
        indices.sort_unstable();
        let Some(dest) = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .set_file_name("extrait.pdf")
            .save_file()
        else {
            return;
        };
        if let Err(e) = session.extract_pages_to_file(&indices, &dest) {
            self.error = Some(format!("Impossible d'extraire les pages : {e}"));
        }
    }

    /// À appeler après toute opération d'édition qui modifie la page
    /// affichée : force la re-rasterisation (le cache de `pdf-app` a déjà
    /// été invalidé côté `Session`, mais `pdf-ui` garde ses propres caches
    /// de texture/miniatures indépendants) et le recalcul du surlignage de
    /// recherche (la position des caractères peut changer si une page a été
    /// insérée/supprimée avant la page courante).
    fn invalidate_after_edit(&mut self) {
        self.texture_state = None;
        self.texture_logical_size = None;
        self.thumbnails.clear();
        self.thumbnail_order.clear();
        // Une insertion/suppression/déplacement de page rend les indices
        // précédemment cochés périmés (Sprint 19) — plus sûr de tout vider
        // que de tenter de les faire suivre.
        self.thumbnail_selection.clear();
        self.page_textures.clear();
        self.highlight_state = None;
        self.selection_anchor = None;
        self.selection_cursor = None;
        self.selection_rects.clear();
        self.selection_text.clear();
        // Les indices d'annotation (`self.annotations`, indexés dans
        // `/Annots`) peuvent changer après n'importe quelle édition — plus
        // sûr de forcer un recalcul (`ensure_annotations`) que de les faire
        // suivre.
        self.annotations_state = None;
        self.selected_annotation = None;
        self.annotation_drag = None;
        self.annotation_drag_preview = None;
        // Une valeur de champ modifiée doit être relue (`ensure_form_fields`)
        // pour préremplir correctement la modale au prochain clic.
        self.form_fields_state = None;
        self.checkbox_fields_state = None;
        self.radio_groups_state = None;
        self.choice_fields_state = None;
        self.choice_field_popup = None;
        self.annotation_style_popup = None;
        self.refresh_render_worker_document();
    }

    /// Envoie les octets à jour du document (éditions en attente incluses)
    /// au thread de rendu en arrière-plan (Sprint 21, #20), avec une
    /// nouvelle génération — à appeler à l'ouverture d'un fichier et après
    /// toute édition, jamais pendant une simple navigation/zoom (qui ne
    /// change pas le contenu du document).
    fn refresh_render_worker_document(&mut self) {
        self.render_generation += 1;
        self.background_requested.clear();
        self.background_error = None;
        if let Some(session) = &self.session {
            match session.current_bytes() {
                Ok(bytes) => self.render_worker.set_document(
                    bytes,
                    self.document_password.clone(),
                    self.render_generation,
                ),
                Err(e) => {
                    self.background_error = Some(format!(
                        "Miniatures et défilement continu indisponibles : {e}"
                    ))
                }
            }
        }
    }

    /// Récupère les pages rastérisées en arrière-plan depuis la dernière
    /// frame (Sprint 21, #20) et les installe dans le cache correspondant
    /// (`thumbnails` ou `page_textures` selon `RenderKind`) — à appeler une
    /// fois par frame, avant de dessiner miniatures/défilement continu.
    /// Ignore silencieusement tout résultat d'une génération périmée (déjà
    /// remplacée par une édition depuis l'envoi de la requête).
    fn drain_background_renders(&mut self, ctx: &egui::Context) {
        for output in self.render_worker.drain_results() {
            let page = match output {
                WorkerOutput::Page(page) => page,
                WorkerOutput::DocumentFailed {
                    generation,
                    message,
                } => {
                    if generation == self.render_generation {
                        self.background_error = Some(format!(
                            "Miniatures et défilement continu indisponibles : {message}"
                        ));
                    }
                    continue;
                }
            };
            if page.generation != self.render_generation {
                continue;
            }
            if page.kind == RenderKind::ContinuousPage {
                let key = (RenderKind::ContinuousPage, page.page_index, page.scale_key);
                // Audit 2026-10-26 #17 : une page rendue à un autre zoom, ou
                // déjà sortie de la fenêtre gardée pendant qu'elle était
                // rastérisée (défilement rapide), n'est même pas chargée en
                // texture ; sa requête est oubliée pour pouvoir être
                // renvoyée si elle redevient visible.
                let wrong_scale = self.page_textures_scale_key != Some(page.scale_key);
                let outside_window = self.continuous_visible_rows.as_ref().is_some_and(|rows| {
                    !continuous_cache_window(rows, CONTINUOUS_CACHE_MARGIN)
                        .contains(&page.page_index)
                });
                if wrong_scale || outside_window {
                    self.background_requested.remove(&key);
                    continue;
                }
            }
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [page.width as usize, page.height as usize],
                &page.rgba,
            );
            let texture = ctx.load_texture(
                format!("bg-{:?}-{}-{}", page.kind, page.page_index, page.scale_key),
                image,
                egui::TextureOptions::LINEAR,
            );
            match page.kind {
                RenderKind::Thumbnail => {
                    if self.thumbnails.insert(page.page_index, texture).is_none() {
                        self.thumbnail_order.push_back(page.page_index);
                        while self.thumbnail_order.len() > THUMBNAIL_CACHE_CAPACITY {
                            if let Some(oldest) = self.thumbnail_order.pop_front() {
                                self.thumbnails.remove(&oldest);
                                // Sinon la clé restée dans `background_requested`
                                // empêchait de redemander cette miniature une
                                // fois revenue à l'écran.
                                self.background_requested.retain(|(kind, index, _)| {
                                    !(*kind == RenderKind::Thumbnail && *index == oldest)
                                });
                            }
                        }
                    }
                }
                RenderKind::ContinuousPage => {
                    self.page_textures.insert(page.page_index, texture);
                }
            }
        }
        self.evict_continuous_pages();
    }

    /// Applique `continuous_pages_to_evict` à `page_textures` (audit
    /// 2026-10-26 #17), et oublie les requêtes correspondantes pour qu'une
    /// page évincée soit redemandée si elle redevient visible.
    fn evict_continuous_pages(&mut self) {
        let Some(visible) = self.continuous_visible_rows.clone() else {
            return;
        };
        let cached: Vec<(usize, usize)> = self
            .page_textures
            .iter()
            .map(|(&index, texture)| {
                let [w, h] = texture.size();
                (index, w.saturating_mul(h).saturating_mul(4))
            })
            .collect();
        let evicted = continuous_pages_to_evict(
            &cached,
            &visible,
            CONTINUOUS_CACHE_MARGIN,
            CONTINUOUS_CACHE_MAX_BYTES,
        );
        if evicted.is_empty() {
            return;
        }
        for index in &evicted {
            self.page_textures.remove(index);
        }
        let evicted: HashSet<usize> = evicted.into_iter().collect();
        self.background_requested.retain(|(kind, index, _)| {
            !(*kind == RenderKind::ContinuousPage && evicted.contains(index))
        });
    }

    /// Lance une recherche plein document et saute directement à la première
    /// page trouvée (s'il y en a une).
    fn run_search(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        match session.find_pages_containing(&self.search_query) {
            Ok(results) => {
                self.search_cursor = 0;
                if let Some(&first) = results.first() {
                    session.goto_page(first);
                    self.scroll_to_page = Some(first);
                }
                self.search_results = Some(results);
                self.highlighted_query = self.search_query.clone();
                self.highlight_state = None; // force le recalcul du surlignage.
            }
            Err(e) => self.error = Some(format!("Erreur de recherche : {e}")),
        }
    }

    /// Interprète `self.goto_page_input` comme un numéro de page 1-based et
    /// y saute (`Session::goto_page` est déjà bornée : une valeur hors
    /// document est simplement ignorée). Un contenu non numérique est
    /// silencieusement ignoré plutôt que de faire planter la saisie.
    fn goto_page_from_input(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Ok(page_number) = self.goto_page_input.trim().parse::<usize>() else {
            return;
        };
        let Some(index) = page_number.checked_sub(1) else {
            return;
        };
        session.goto_page(index);
        self.scroll_to_page = Some(session.page_index());
    }

    fn set_zoom(&mut self, zoom: f32) {
        self.zoom = zoom.clamp(ZOOM_MIN, ZOOM_MAX);
    }

    /// Ajuste le zoom pour que la largeur de la page courante (à 100 %,
    /// indépendamment du zoom actuel) remplisse `available_width` (points
    /// logiques `egui`, la largeur de la zone de dessin de la page) — le
    /// réglage qu'utilisent la plupart des lecteurs PDF par défaut, absent
    /// jusqu'ici (zoom toujours figé à 100 % à l'ouverture).
    fn fit_to_width(&mut self, available_width: f32) {
        let Some(session) = &self.session else {
            return;
        };
        let Ok(media_box) = session.current_page_media_box() else {
            return;
        };
        let page_width = media_box[2] - media_box[0];
        if page_width <= 0.0 {
            return;
        }
        // Petite marge pour ne pas déclencher la barre de défilement
        // horizontale à cause d'un arrondi.
        self.set_zoom((available_width - 4.0) / page_width as f32);
    }

    /// "↕ Ajuster à la page" (Sprint 21, #10) : comme `fit_to_width`, mais
    /// prend le zoom le plus petit des deux dimensions pour que la page
    /// entière (largeur **et** hauteur) tienne dans la zone disponible,
    /// plutôt que seulement sa largeur.
    fn fit_to_page(&mut self, available: egui::Vec2) {
        let Some(session) = &self.session else {
            return;
        };
        let Ok(media_box) = session.current_page_media_box() else {
            return;
        };
        let page_width = media_box[2] - media_box[0];
        let page_height = media_box[3] - media_box[1];
        if page_width <= 0.0 || page_height <= 0.0 {
            return;
        }
        let zoom_for_width = (available.x - 4.0) / page_width as f32;
        let zoom_for_height = (available.y - 4.0) / page_height as f32;
        self.set_zoom(zoom_for_width.min(zoom_for_height));
    }

    /// Raccourcis clavier globaux : `⌘F` donne le focus au champ de
    /// recherche, `⌘+`/`⌘-`/`⌘0` zooment/réinitialisent, flèches
    /// gauche/droite et Page Haut/Bas changent de page — ces derniers
    /// seulement quand aucun widget texte n'a le focus (`wants_keyboard_input`)
    /// pour ne pas voler les flèches à la saisie dans le champ de recherche.
    fn handle_keyboard_shortcuts(&mut self, ctx: &egui::Context) {
        if self.session.is_none() {
            return;
        }

        let (focus_search, focus_goto_page, zoom_in, zoom_out, zoom_reset) = ctx.input(|i| {
            (
                i.modifiers.command && i.key_pressed(egui::Key::F),
                i.modifiers.command && i.key_pressed(egui::Key::G),
                i.modifiers.command
                    && (i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals)),
                i.modifiers.command && i.key_pressed(egui::Key::Minus),
                i.modifiers.command && i.key_pressed(egui::Key::Num0),
            )
        });
        if focus_search {
            self.search_bar_open = true;
            ctx.memory_mut(|m| {
                m.request_focus(egui::Id::new(SEARCH_FIELD_ID));
            });
        }
        if focus_goto_page {
            ctx.memory_mut(|m| {
                m.request_focus(egui::Id::new(GOTO_PAGE_FIELD_ID));
            });
        }
        if zoom_in {
            self.set_zoom(self.zoom + 0.25);
        }
        if zoom_out {
            self.set_zoom(self.zoom - 0.25);
        }
        if zoom_reset {
            self.set_zoom(1.0);
        }

        if ctx.wants_keyboard_input() {
            return; // laisse les flèches au champ de texte actuellement focus.
        }
        let (prev_page, next_page) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::PageUp),
                i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::PageDown),
            )
        });
        if prev_page {
            if let Some(session) = &mut self.session {
                session.prev_page();
                self.scroll_to_page = Some(session.page_index());
            }
        }
        if next_page {
            if let Some(session) = &mut self.session {
                session.next_page();
                self.scroll_to_page = Some(session.page_index());
            }
        }
    }

    /// Saute à l'occurrence suivante/précédente (cyclique) dans
    /// `search_results`, sans relancer la recherche.
    fn jump_to_match(&mut self, delta: isize) {
        let Some(results) = &self.search_results else {
            return;
        };
        if results.is_empty() {
            return;
        }
        let len = results.len() as isize;
        let next = (self.search_cursor as isize + delta).rem_euclid(len) as usize;
        self.search_cursor = next;
        let target = results[next];
        if let Some(session) = &mut self.session {
            session.goto_page(target);
        }
        self.scroll_to_page = Some(target);
    }

    /// Re-rastérise la page courante si la page ou le zoom affiché a changé
    /// depuis la dernière frame ; sinon réutilise la texture GPU existante.
    fn ensure_texture(&mut self, ctx: &egui::Context) {
        let Some(session) = &self.session else {
            return;
        };
        if session.page_count() == 0 {
            return;
        }

        // Quantifie le zoom pour éviter de re-rasteriser à chaque frame à
        // cause du bruit en virgule flottante des sliders.
        let zoom_key = (self.zoom * 1000.0).round() as u32;
        let page_index = session.page_index();
        // Densité de rendu (au moins `MIN_RENDER_DENSITY`, voir sa doc) :
        // sans elle, sur un écran non-Retina la page serait rastérisée à
        // 1 pixel bitmap par point, d'où un rendu flou/crénelé — en
        // particulier visible sur du texte en gras à petite taille.
        let pixel_ratio = render_density(ctx);
        let pixel_ratio_key = (pixel_ratio * 1000.0).round() as u32;
        if self.texture_state == Some((page_index, zoom_key, pixel_ratio_key)) {
            return; // déjà à jour.
        }

        match session.render_current_page(self.zoom as f64 * pixel_ratio as f64) {
            Ok(rendered) => {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [rendered.width as usize, rendered.height as usize],
                    &rendered.rgba,
                );
                self.texture = Some(ctx.load_texture("page", image, egui::TextureOptions::LINEAR));
                // Taille d'affichage en points logiques : la texture a été
                // rendue `pixel_ratio` fois plus grande que ça exprès (voir
                // ci-dessus), donc on divise pour revenir à la taille voulue
                // à l'écran plutôt que de laisser `egui::Image` utiliser la
                // taille de texture telle quelle.
                self.texture_logical_size = Some(egui::vec2(
                    rendered.width as f32 / pixel_ratio,
                    rendered.height as f32 / pixel_ratio,
                ));
                self.texture_state = Some((page_index, zoom_key, pixel_ratio_key));
                self.error = None;
            }
            Err(e) => {
                self.error = Some(format!("Erreur de rendu page {}: {e}", page_index));
                self.texture = None;
            }
        }
    }

    /// Recalcule `highlight_rects` si la page affichée ou la requête
    /// surlignée a changé depuis le dernier appel.
    fn ensure_highlights(&mut self) {
        let Some(session) = &self.session else {
            self.highlight_rects.clear();
            return;
        };
        if self.highlighted_query.is_empty() {
            self.highlight_rects.clear();
            self.highlight_state = None;
            return;
        }

        let key = (session.page_index(), self.highlighted_query.clone());
        if self.highlight_state.as_ref() == Some(&key) {
            return; // déjà à jour.
        }

        match session.find_matches_on_current_page(&self.highlighted_query) {
            Ok(rects) => self.highlight_rects = rects,
            Err(_) => self.highlight_rects.clear(),
        }
        self.highlight_state = Some(key);
    }

    /// Charge (et met en cache) la texture de la miniature de `index`, si ce
    /// n'est pas déjà fait. Rendue à `THUMBNAIL_SCALE * pixels_per_point`
    /// pour rester nette sur écran Retina (voir `ensure_texture`) ; la
    /// taille d'affichage logique est renvoyée pour que l'appelant
    /// (`show_thumbnail_panel`) l'utilise avec `fit_to_exact_size`.
    fn ensure_thumbnail(&mut self, index: usize, ctx: &egui::Context) -> Option<egui::Vec2> {
        let pixel_ratio = render_density(ctx);
        if let Some(texture) = self.thumbnails.get(&index) {
            let [w, h] = texture.size();
            return Some(egui::vec2(w as f32 / pixel_ratio, h as f32 / pixel_ratio));
        }
        self.session.as_ref()?;
        // Pas encore en cache : demande le rendu au thread d'arrière-plan
        // (Sprint 21, #20) plutôt que de bloquer cette frame sur
        // `Session::render_page` — le résultat sera livré par
        // `drain_background_renders` à une frame suivante. `None` ici
        // signifie juste "pas encore prêt", pas une erreur.
        let scale = THUMBNAIL_SCALE * pixel_ratio as f64;
        let scale_key = (scale * 1000.0).round() as u32;
        let key = (RenderKind::Thumbnail, index, scale_key);
        if self.background_requested.insert(key) {
            self.render_worker.request_render(
                RenderKind::Thumbnail,
                index,
                scale,
                scale_key,
                self.render_generation,
            );
            ctx.request_repaint();
        }
        None
    }

    /// Dessine le panneau de miniatures et retourne l'index de page cliqué,
    /// le cas échéant (la navigation elle-même est faite par l'appelant pour
    /// éviter d'emprunter `self.session` en même temps que `self.thumbnails`).
    ///
    /// Sprint 19 (manipulation de pages) : chaque miniature est une source de
    /// glisser-déposer (`egui::Ui::dnd_drag_source`/`dnd_drop_zone`, API
    /// intégrée depuis `egui` 0.24) pour réordonner les pages, porte une case
    /// à cocher pour la sélection multiple (utilisée par "✂ Extraire…") et
    /// deux boutons 🗑/↻ (supprimer/pivoter). La barre au-dessus du panneau
    /// donne accès à l'insertion (page vierge, image, autre PDF).
    fn show_thumbnail_panel(&mut self, ctx: &egui::Context) -> Option<usize> {
        let page_count = self.session.as_ref()?.page_count();
        let current = self.session.as_ref()?.page_index();
        let mut clicked = None;
        let mut reorder: Option<(usize, usize)> = None;
        let mut delete_requested: Option<usize> = None;
        let mut rotate_requested: Option<usize> = None;

        // Hauteur de ligne uniforme dérivée de la page 0, en points logiques
        // (voir `show_continuous_scroll` pour la même approche et sa
        // limitation documentée sur les documents à pages hétérogènes) :
        // `THUMBNAIL_SCALE` étant un facteur de mise à l'échelle en points
        // PDF -> pixels de texture, la taille logique affichée (après
        // division par `pixel_ratio`, voir `ensure_thumbnail`) vaut
        // directement `dimension_pdf * THUMBNAIL_SCALE`, sans avoir besoin
        // d'attendre qu'une texture existe pour l'estimer.
        let thumbnail_row_height = self
            .session
            .as_ref()
            .and_then(|s| s.page_media_box(0).ok())
            .map(|mb| (mb[3] - mb[1]) * THUMBNAIL_SCALE)
            .unwrap_or(150.0) as f32
            // Case à cocher + libellé/boutons + marges du cadre.
            + 56.0;

        egui::SidePanel::left("thumbnails")
            .resizable(true)
            .default_width(170.0)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("+ Page")
                        .on_hover_text("Insérer une page vierge après la page courante")
                        .clicked()
                    {
                        self.insert_blank_page(current + 1);
                    }
                    if ui
                        .button("+ Image…")
                        .on_hover_text("Insérer une image JPEG comme nouvelle page")
                        .clicked()
                    {
                        self.insert_image_page_dialog(current + 1);
                    }
                    if ui
                        .button("Fusionner PDF…")
                        .on_hover_text("Fusionner un autre PDF à la fin du document")
                        .clicked()
                    {
                        self.merge_pdf_dialog();
                    }
                });
                if !self.thumbnail_selection.is_empty()
                    && ui
                        .button(format!("Extraire ({})…", self.thumbnail_selection.len()))
                        .clicked()
                {
                    self.extract_selection_dialog();
                }
                ui.separator();

                // Audit 2026-10-26 #31 : le thread de rendu n'a pas pu
                // ouvrir le document — le dire plutôt que d'afficher une
                // liste vide indéfiniment.
                if let Some(message) = &self.background_error {
                    ui.colored_label(theme::DANGER, message);
                    return;
                }

                // AUDIT_FIXES_2026-09-03.md #13 : `show_rows` plutôt qu'un
                // simple `for index in 0..page_count` dans une
                // `ScrollArea::vertical().show(...)` — sans virtualisation,
                // un document de plusieurs milliers de pages demandait un
                // rendu pour *chaque* page dès l'ouverture du panneau, pas
                // seulement celles réellement visibles (voir `ensure_thumbnail`,
                // dont chaque appel manqué en cache pousse une requête au
                // thread de rendu en arrière-plan).
                egui::ScrollArea::vertical().show_rows(
                    ui,
                    thumbnail_row_height,
                    page_count,
                    |ui, row_range| {
                        for index in row_range {
                            let Some(logical_size) = self.ensure_thumbnail(index, ctx) else {
                                continue;
                            };
                            let Some(texture) = self.thumbnails.get(&index).cloned() else {
                                continue;
                            };
                            let mut selected = self.thumbnail_selection.contains(&index);

                            let frame = egui::Frame::default().inner_margin(4.0);
                            let (_drop_area, dragged_from) =
                                ui.dnd_drop_zone::<usize, _>(frame, |ui| {
                                    ui.dnd_drag_source(
                                        egui::Id::new("thumb_drag").with(index),
                                        index,
                                        |ui| {
                                            ui.vertical_centered(|ui| {
                                                if ui.checkbox(&mut selected, "").changed() {
                                                    if selected {
                                                        self.thumbnail_selection.insert(index);
                                                    } else {
                                                        self.thumbnail_selection.remove(&index);
                                                    }
                                                }
                                                let image = egui::Image::new(&texture)
                                                    .fit_to_exact_size(logical_size);
                                                let response = ui.add(
                                                    egui::ImageButton::new(image)
                                                        .selected(index == current),
                                                );
                                                if response.clicked() {
                                                    clicked = Some(index);
                                                }
                                                ui.horizontal(|ui| {
                                                    ui.label(format!("{}", index + 1));
                                                    if ui
                                                        .small_button("Suppr.")
                                                        .on_hover_text("Supprimer cette page")
                                                        .clicked()
                                                    {
                                                        delete_requested = Some(index);
                                                    }
                                                    if ui
                                                        .small_button("Pivoter")
                                                        .on_hover_text("Pivoter de 90°")
                                                        .clicked()
                                                    {
                                                        rotate_requested = Some(index);
                                                    }
                                                });
                                            });
                                        },
                                    );
                                });
                            if let Some(&from) = dragged_from.as_deref() {
                                reorder = Some((from, index));
                            }
                        }
                    },
                );
            });

        if let Some((from, to)) = reorder {
            if from != to {
                self.move_page(from, to);
            }
        }
        if let Some(index) = delete_requested {
            self.delete_page(index);
        }
        if let Some(index) = rotate_requested {
            self.rotate_page(index);
        }

        clicked
    }

    /// Consomme le prochain simple clic sur la page pendant que
    /// `self.add_text_mode` est armé (#30) : ouvre `text_modal` pour saisir
    /// le texte à ajouter, positionné à l'endroit cliqué (boîte de taille
    /// fixe `NEW_TEXT_BOX_SIZE`, l'utilisateur ne la redimensionne pas
    /// encore), puis désarme le mode.
    fn handle_add_text_click(
        &mut self,
        response: &egui::Response,
        media_box: [f64; 4],
        scale: f64,
    ) {
        if !response.clicked() {
            return;
        }
        let Some(pos) = response.interact_pointer_pos() else {
            return;
        };
        let (px, py) = screen_to_page(pos, response.rect, media_box, scale);
        let rect = [px, py - NEW_TEXT_BOX_SIZE.1, px + NEW_TEXT_BOX_SIZE.0, py];
        self.text_modal = Some(TextInputModal {
            action: PendingTextAction::AddFreeText { rect },
            input: String::new(),
        });
        self.add_text_mode = false;
    }

    /// Sélectionne (`self.selected_annotation`) l'annotation de
    /// `self.annotations` dont le rectangle contient le point cliqué, ou
    /// efface la sélection si le clic tombe en dehors de toute annotation
    /// (#32) — appelé uniquement hors du mode "📝 Ajouter texte", voir
    /// l'appelant.
    fn handle_annotation_click(
        &mut self,
        response: &egui::Response,
        media_box: [f64; 4],
        scale: f64,
    ) {
        if !response.clicked() {
            return;
        }
        let Some(pos) = response.interact_pointer_pos() else {
            return;
        };
        let (px, py) = screen_to_page(pos, response.rect, media_box, scale);
        self.selected_annotation = self
            .annotations
            .iter()
            .find(|a| px >= a.rect[0] && px <= a.rect[2] && py >= a.rect[1] && py <= a.rect[3])
            .map(|a| a.index);
    }

    /// Démarre/poursuit/termine un glissement de déplacement ou de
    /// redimensionnement de `selected_annotation` (#32). Renvoie `true` si
    /// le glissement de cette frame concerne une annotation — l'appelant ne
    /// doit alors pas aussi le traiter comme une sélection/un glissement de
    /// sélection de texte (voir le commentaire au point d'appel).
    ///
    /// Ne modifie jamais `pdf-edit` pendant le glissement lui-même : chaque
    /// frame de `dragged()` recalcule seulement `annotation_drag_preview`
    /// (affichage), et c'est uniquement `drag_stopped()` qui commet le rect
    /// final via `Session::set_annotation_rect_on_current_page` — un seul
    /// `EditOp`/entrée d'annulation par glissement, pas une par frame.
    fn handle_annotation_drag(
        &mut self,
        response: &egui::Response,
        media_box: [f64; 4],
        scale: f64,
    ) -> bool {
        if let Some(drag) = self.annotation_drag {
            if response.dragged() {
                if let Some(pos) = response.interact_pointer_pos() {
                    self.annotation_drag_preview =
                        Some(compute_annotation_drag_rect(drag, pos, scale));
                }
                return true;
            }
            if response.drag_stopped() {
                self.annotation_drag = None;
                let index = self.selected_annotation;
                let rect = self.annotation_drag_preview.take();
                if let (Some(index), Some(rect), Some(session)) = (index, rect, &mut self.session) {
                    match session.set_annotation_rect_on_current_page(index, rect) {
                        Ok(()) => self.invalidate_after_edit(),
                        Err(e) => {
                            self.error = Some(format!("Impossible de déplacer l'annotation : {e}"))
                        }
                    }
                }
                return true;
            }
            // Glissement toujours actif mais ni `dragged()` ni
            // `drag_stopped()` cette frame (rare, ex. perte de focus) :
            // consommé quand même pour ne pas laisser retomber sur la
            // sélection de texte au milieu d'un glissement.
            return true;
        }

        if !response.drag_started() {
            return false;
        }
        let Some(index) = self.selected_annotation else {
            return false;
        };
        let Some(annot) = self.annotations.iter().find(|a| a.index == index) else {
            return false;
        };
        let Some(pos) = response.interact_pointer_pos() else {
            return false;
        };
        let screen_rect = page_rect_to_screen(annot.rect, response.rect, media_box, scale);
        let hit_corner = annotation_screen_corners(screen_rect)
            .into_iter()
            .find(|(_, corner_pos)| corner_pos.distance(pos) <= ANNOTATION_HANDLE_HALF * 1.8)
            .map(|(corner, _)| corner);

        if let Some(corner) = hit_corner {
            self.annotation_drag = Some(AnnotationDrag::Resize {
                corner,
                start_pointer: pos,
                start_rect: annot.rect,
            });
            self.annotation_drag_preview = Some(annot.rect);
            true
        } else if screen_rect.contains(pos) {
            self.annotation_drag = Some(AnnotationDrag::Move {
                start_pointer: pos,
                start_rect: annot.rect,
            });
            self.annotation_drag_preview = Some(annot.rect);
            true
        } else {
            false
        }
    }

    /// Consomme le prochain simple clic sur la page tombant dans le rect
    /// d'un champ de formulaire texte de `self.form_fields` (Sprint 23) :
    /// ouvre `text_modal` préremplie avec la valeur actuelle du champ.
    /// Renvoie `true` si le clic a été consommé (appelant : ne pas aussi
    /// traiter ce même clic comme une sélection/un clic d'annotation).
    fn handle_form_field_click(
        &mut self,
        response: &egui::Response,
        media_box: [f64; 4],
        scale: f64,
    ) -> bool {
        if !response.clicked() {
            return false;
        }
        let Some(pos) = response.interact_pointer_pos() else {
            return false;
        };
        let (px, py) = screen_to_page(pos, response.rect, media_box, scale);
        let Some(field) = self
            .form_fields
            .iter()
            .find(|f| px >= f.rect[0] && px <= f.rect[2] && py >= f.rect[1] && py <= f.rect[3])
        else {
            return false;
        };
        self.text_modal = Some(TextInputModal {
            action: PendingTextAction::FillForm {
                field_name: field.name.clone(),
            },
            input: field.value.clone(),
        });
        true
    }

    /// Affiche la boîte de dialogue de saisie de texte (#30/#40), le cas
    /// échéant — une fenêtre flottante `egui::Window` plutôt qu'un panneau
    /// fixe, pour rester au-dessus du contenu de la page sans en changer la
    /// disposition.
    fn show_text_modal(&mut self, ctx: &egui::Context) {
        let Some(modal) = &mut self.text_modal else {
            return;
        };
        let title = match modal.action {
            PendingTextAction::AddFreeText { .. } => "Ajouter du texte",
            PendingTextAction::ReplaceText { .. } => "Remplacer le texte sélectionné",
            PendingTextAction::FillForm { .. } => "Remplir le champ de formulaire",
        };
        let mut confirmed = false;
        let mut cancelled = false;
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                let response = ui.add(
                    egui::TextEdit::singleline(&mut modal.input)
                        .id(egui::Id::new("text_modal_input")),
                );
                response.request_focus();
                let submitted =
                    response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.horizontal(|ui| {
                    if ui.button("OK").clicked() || submitted {
                        confirmed = true;
                    }
                    if ui.button("Annuler").clicked() {
                        cancelled = true;
                    }
                });
            });
        if confirmed {
            self.confirm_text_modal();
        } else if cancelled {
            self.text_modal = None;
        }
    }

    /// Boîte de confirmation pour `redact_confirm` (`ROADMAP_IMPROVEMENT.md`
    /// §1.2) — action destructive et irréversible (le contenu retiré n'est
    /// pas juste masqué mais réellement supprimé du fichier une fois
    /// enregistré), jamais appliquée sans ce passage explicite.
    fn show_redact_confirm(&mut self, ctx: &egui::Context) {
        let Some(rect) = self.redact_confirm else {
            return;
        };
        let mut confirmed = false;
        let mut cancelled = false;
        egui::Window::new("Confirmer le caviardage")
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(
                    "Le contenu de cette zone (texte, formes, images) sera retiré du document — \
                     contrairement à \"Remplacer\", qui ne fait que le masquer visuellement. \
                     \"Annuler\" (⌘Z) reste possible avant enregistrement ; une fois enregistré, \
                     le contenu original ne sera plus récupérable, même dans le fichier.",
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Confirmer").clicked() {
                        confirmed = true;
                    }
                    if ui.button("Annuler").clicked() {
                        cancelled = true;
                    }
                });
            });
        if confirmed {
            self.perform_redact(rect);
        } else if cancelled {
            self.redact_confirm = None;
        }
    }

    /// Met à jour la sélection de texte à partir du glissement de souris sur
    /// `response` (l'image de la page), et recalcule le texte/les
    /// rectangles sélectionnés en conséquence. Invalide la sélection
    /// précédente si la page affichée a changé entre-temps.
    fn handle_text_selection(
        &mut self,
        response: &egui::Response,
        media_box: [f64; 4],
        scale: f64,
    ) {
        let Some(page_index) = self.session.as_ref().map(|s| s.page_index()) else {
            return;
        };
        if self.selection_page != Some(page_index) {
            self.selection_anchor = None;
            self.selection_cursor = None;
            self.selection_rects.clear();
            self.selection_text.clear();
            self.selection_page = Some(page_index);
        }

        // Triple-clic (ligne) et double-clic (mot) avant le glissement : un
        // double/triple-clic est aussi rapporté comme `clicked()`/parfois
        // `drag_started()` par `egui` selon la plateforme, donc l'ordre des
        // branches ci-dessous importe — les cas les plus spécifiques
        // d'abord.
        let word_or_line_click = if response.triple_clicked() {
            Some(false) // false = ligne
        } else if response.double_clicked() {
            Some(true) // true = mot
        } else {
            None
        };

        if let Some(is_word) = word_or_line_click {
            if let Some(pos) = response.interact_pointer_pos() {
                let point = screen_to_page(pos, response.rect, media_box, scale);
                let index = self
                    .session
                    .as_ref()
                    .and_then(|s| s.char_index_at_on_current_page(point).ok().flatten());
                if let Some(index) = index {
                    let range = self.session.as_ref().and_then(|s| {
                        if is_word {
                            s.word_range_at_on_current_page(index).ok()
                        } else {
                            s.line_range_at_on_current_page(index).ok()
                        }
                    });
                    if let Some(range) = range.filter(|r| r.end > r.start) {
                        self.selection_anchor = Some(range.start);
                        self.selection_cursor = Some(range.end - 1);
                    }
                }
            }
        } else if response.drag_started() {
            if let Some(pos) = response.interact_pointer_pos() {
                let point = screen_to_page(pos, response.rect, media_box, scale);
                self.selection_anchor = self
                    .session
                    .as_ref()
                    .and_then(|s| s.char_index_at_on_current_page(point).ok().flatten());
                self.selection_cursor = self.selection_anchor;
            }
        } else if response.dragged() {
            if let Some(pos) = response.interact_pointer_pos() {
                let point = screen_to_page(pos, response.rect, media_box, scale);
                self.selection_cursor = self
                    .session
                    .as_ref()
                    .and_then(|s| s.char_index_at_on_current_page(point).ok().flatten());
            }
        } else if response.clicked() {
            // Simple clic (pas de glissement) : efface la sélection.
            self.selection_anchor = None;
            self.selection_cursor = None;
        }

        // Pas de garde `a != b` : un double/triple-clic sur un mot/une ligne
        // d'un seul caractère doit tout de même produire une sélection d'un
        // caractère (voir ci-dessus) ; un simple clic sans glissement est
        // géré séparément (`response.clicked()`, efface déjà la sélection).
        let range = match (self.selection_anchor, self.selection_cursor) {
            (Some(a), Some(b)) => Some(a.min(b)..a.max(b) + 1),
            _ => None,
        };
        match range {
            Some(range) => match self
                .session
                .as_ref()
                .map(|s| s.selection_on_current_page(range))
            {
                Some(Ok((text, rects))) => {
                    self.selection_text = text;
                    self.selection_rects = rects;
                }
                _ => {
                    self.selection_text.clear();
                    self.selection_rects.clear();
                }
            },
            None => {
                self.selection_text.clear();
                self.selection_rects.clear();
            }
        }
    }

    /// Dessine le panneau de signets (table des matières) et retourne
    /// l'index de page cliqué, le cas échéant. `None` (pas seulement un
    /// panneau vide) si le document n'a pas de `/Outlines` — l'appelant
    /// n'affiche alors pas le panneau du tout.
    fn show_outline_panel(&mut self, ctx: &egui::Context) -> Option<usize> {
        let outline = self.session.as_ref()?.outline().ok()?;
        if outline.is_empty() {
            return None;
        }

        let mut clicked = None;
        egui::SidePanel::left("outline")
            .resizable(true)
            .default_width(180.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    render_outline_items(ui, &outline, 0, &mut clicked);
                });
            });
        clicked
    }

    /// Affiche toutes les pages du document empilées verticalement dans une
    /// seule zone de défilement. Virtualisé via `ScrollArea::show_rows` :
    /// seules les pages dont la ligne tombe dans (ou près de) la zone
    /// visible sont rastérisées/chargées en texture, ce qui reste praticable
    /// sur un document de plusieurs centaines de pages.
    fn show_continuous_scroll(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // Densité de rendu (voir `ensure_texture`/`render_density` pour le
        // même souci en mode page unique) : sans elle, les pages du
        // défilement continu seraient floues/crénelées sur un écran
        // non-Retina.
        let pixel_ratio = render_density(ctx);
        let zoom_key = (self.zoom * 1000.0).round() as u32;
        let pixel_ratio_key = (pixel_ratio * 1000.0).round() as u32;
        let zoom = self.zoom as f64;
        let scale = zoom * pixel_ratio as f64;
        let scale_key = (scale * 1000.0).round() as u32;
        if self.page_textures_zoom_key != Some((zoom_key, pixel_ratio_key)) {
            self.page_textures.clear();
            self.page_textures_zoom_key = Some((zoom_key, pixel_ratio_key));
            // Les requêtes encore en vol à l'ancien zoom seront ignorées à
            // leur arrivée (`drain_background_renders`) : inutile de les
            // garder comme "déjà demandées".
            self.background_requested
                .retain(|(kind, ..)| *kind != RenderKind::ContinuousPage);
        }
        self.page_textures_scale_key = Some(scale_key);

        if let Some(message) = &self.background_error {
            ui.colored_label(theme::DANGER, message);
            return;
        }
        let Some(session) = &self.session else {
            return;
        };
        let page_count = session.page_count();
        if page_count == 0 {
            return;
        }
        // Hauteur de ligne uniforme dérivée de la page 0 (voir limitation
        // en tête de fichier : documents à pages de tailles hétérogènes).
        let Ok(media_box) = session.page_media_box(0) else {
            return;
        };
        let page_logical_size = egui::vec2(
            ((media_box[2] - media_box[0]) * zoom) as f32,
            ((media_box[3] - media_box[1]) * zoom) as f32,
        );
        let row_height = page_logical_size.y + 8.0;

        let mut scroll_area = egui::ScrollArea::vertical();
        if let Some(target) = self.scroll_to_page.take() {
            scroll_area = scroll_area.vertical_scroll_offset(target as f32 * row_height);
        }

        // Sprint 21 (#20) : les pages manquantes sont demandées au thread de
        // rendu en arrière-plan plutôt que rastérisées ici de façon
        // bloquante — c'est justement ce qui pouvait geler l'UI sur un gros
        // document en défilement continu. Le résultat, s'il n'est pas
        // encore prêt, laisse simplement un espace réservé (`add_space`)
        // pour ne pas faire sauter le défilement une fois la page arrivée.
        let page_textures = &mut self.page_textures;
        let background_requested = &mut self.background_requested;
        let render_worker = &self.render_worker;
        let render_generation = self.render_generation;
        let mut visible_rows = None;
        scroll_area.show_rows(ui, row_height, page_count, |ui, row_range| {
            visible_rows = Some(row_range.clone());
            for index in row_range {
                if !page_textures.contains_key(&index) {
                    let key = (RenderKind::ContinuousPage, index, scale_key);
                    if background_requested.insert(key) {
                        render_worker.request_render(
                            RenderKind::ContinuousPage,
                            index,
                            scale,
                            scale_key,
                            render_generation,
                        );
                        ctx.request_repaint();
                    }
                }
                if let Some(texture) = page_textures.get(&index) {
                    ui.vertical_centered(|ui| {
                        ui.add(egui::Image::new(texture).fit_to_exact_size(page_logical_size));
                    });
                } else {
                    ui.add_space(page_logical_size.y);
                }
                ui.add_space(8.0);
            }
        });
        // Audit 2026-10-26 #17 : évince tout ce qui est loin des lignes
        // visibles de cette frame (voir `continuous_pages_to_evict`).
        if visible_rows.is_some() {
            self.continuous_visible_rows = visible_rows;
            self.evict_continuous_pages();
        }
    }

    /// Cœur du rendu de cet onglet pour la frame courante — tout ce que
    /// faisait `ViewerApp::update` avant l'introduction des onglets
    /// multi-documents (Sprint 49), à l'exception de la barre de menus
    /// native et de la barre d'onglets elle-même (globales à l'application,
    /// gérées par `ViewerApp::update`). Retourne les actions qui doivent
    /// remonter au niveau de l'application (voir `DocumentTabOutcome`).
    fn update_content(&mut self, ctx: &egui::Context) -> DocumentTabOutcome {
        let mut outcome = DocumentTabOutcome::default();

        // Récupère les miniatures/pages rastérisées en arrière-plan depuis
        // la frame précédente (Sprint 21, #20) — non bloquant, avant tout
        // dessin qui pourrait en avoir besoin cette frame.
        self.drain_background_renders(ctx);

        self.handle_keyboard_shortcuts(ctx);

        egui::TopBottomPanel::top("toolbar")
            .frame(egui::Frame::default().inner_margin(egui::Margin::symmetric(8.0, 6.0)))
            .show(ctx, |ui| {
                // Disposition responsive : chaque groupe logique de contrôles
                // (navigation, zoom, sélection...) est construit dans son
                // propre `ui.horizontal(...)`, une sous-`Ui` qu'`egui` traite
                // comme un seul bloc indivisible pour la mise en page. En
                // enveloppant l'ensemble dans `horizontal_wrapped`, une fenêtre
                // trop étroite fait passer des groupes entiers à la ligne
                // suivante plutôt que de forcer un défilement horizontal (mauvaise
                // ergonomie sur une barre d'outils) ou de couper un groupe en
                // plein milieu (ce qui arriverait avec un `horizontal_wrapped`
                // à plat, bouton par bouton).
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    toolbar_group(ui, |ui| {
                        // "Ouvrir…" ouvre toujours un **nouvel onglet**
                        // (Sprint 49) plutôt que de remplacer le document de
                        // cet onglet — voir `DocumentTabOutcome`. Mise en
                        // avant visuelle (fond accent) : c'est l'action
                        // principale de la barre d'outils, elle ne doit pas
                        // se fondre parmi les autres boutons.
                        let open_button = egui::Button::new(
                            egui::RichText::new("Ouvrir…").color(theme::TEXT_PRIMARY),
                        )
                        .fill(theme::ACCENT);
                        if ui.add(open_button).clicked() {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("PDF", &["pdf"])
                                .pick_file()
                            {
                                outcome.open_in_new_tab = Some(path);
                            }
                        }
                    });

                    let (page_index, page_count) = self
                        .session
                        .as_ref()
                        .map(|s| (s.page_index(), s.page_count()))
                        .unwrap_or((0, 0));
                    let has_doc = self.session.is_some();

                    toolbar_group(ui, |ui| {
                        with_enabled(ui, has_doc, |ui| {
                            // `Button::selected` (plutôt que `toggle_value`,
                            // qui dessine une `SelectableLabel` sans fond au
                            // repos) pour que ces panneaux se lisent comme de
                            // vraies commandes cliquables, pas du texte plat.
                            if ui
                                .add(egui::Button::new("Miniatures").selected(self.show_thumbnails))
                                .clicked()
                            {
                                self.show_thumbnails = !self.show_thumbnails;
                            }
                            if ui
                                .add(egui::Button::new("Signets").selected(self.show_outline))
                                .clicked()
                            {
                                self.show_outline = !self.show_outline;
                            }
                            if ui
                                .add(egui::Button::new("Continu").selected(self.continuous_scroll))
                                .clicked()
                            {
                                self.continuous_scroll = !self.continuous_scroll;
                            }
                        });
                    });

                    toolbar_group(ui, |ui| {
                        with_enabled(ui, has_doc && page_index > 0, |ui| {
                            if ui.button("< Précédente").clicked() {
                                if let Some(session) = &mut self.session {
                                    session.prev_page();
                                    self.scroll_to_page = Some(session.page_index());
                                }
                            }
                        });
                        if has_doc {
                            ui.label("Page");
                            let response = ui.add_sized(
                                [40.0, ui.available_height().min(20.0)],
                                egui::TextEdit::singleline(&mut self.goto_page_input)
                                    .id(egui::Id::new(GOTO_PAGE_FIELD_ID))
                                    .hint_text((page_index + 1).to_string()),
                            );
                            let submitted = response.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if submitted {
                                self.goto_page_from_input();
                                self.goto_page_input.clear();
                            }
                            ui.label(format!("/ {}", page_count.max(1)));
                        } else {
                            ui.weak("Aucun document");
                        }
                        with_enabled(ui, has_doc && page_index + 1 < page_count, |ui| {
                            if ui.button("Suivante >").clicked() {
                                if let Some(session) = &mut self.session {
                                    session.next_page();
                                    self.scroll_to_page = Some(session.page_index());
                                }
                            }
                        });
                    });

                    toolbar_group(ui, |ui| {
                        with_enabled(ui, has_doc, |ui| {
                            if ui.button("-").on_hover_text("Zoom arrière").clicked() {
                                self.set_zoom(self.zoom - 0.25);
                            }
                            ui.label(format!("{:.0}%", self.zoom * 100.0));
                            if ui.button("+").on_hover_text("Zoom avant").clicked() {
                                self.set_zoom(self.zoom + 0.25);
                            }
                            // Les préréglages de zoom (taille réelle, ajuster à
                            // la largeur/à la page) sont des actions ponctuelles
                            // plutôt que des contrôles consultés en continu —
                            // regroupés dans un menu déroulant pour ne pas
                            // occuper trois boutons en permanence sur la ligne.
                            ui.menu_button("Zoom…", |ui| {
                                if ui.button("Taille réelle (100 %)").clicked() {
                                    self.set_zoom(1.0);
                                    ui.close_menu();
                                }
                                if ui.button("Ajuster à la largeur").clicked() {
                                    self.fit_width_requested = true;
                                    ui.close_menu();
                                }
                                if ui.button("Ajuster à la page").clicked() {
                                    self.fit_page_requested = true;
                                    ui.close_menu();
                                }
                            });
                        });
                    });

                    toolbar_group(ui, |ui| {
                        with_enabled(ui, has_doc, |ui| {
                            // Ligne de recherche masquée par défaut (voir
                            // `search_bar_open`) : ce bouton la fait
                            // apparaître/disparaître plutôt que de lui
                            // réserver une ligne entière en permanence.
                            if ui
                                .add(egui::Button::new("Rechercher").selected(self.search_bar_open))
                                .clicked()
                            {
                                self.search_bar_open = !self.search_bar_open;
                                if self.search_bar_open {
                                    ui.memory_mut(|m| {
                                        m.request_focus(egui::Id::new(SEARCH_FIELD_ID));
                                    });
                                }
                            }
                        });
                    });

                    if !self.selection_text.is_empty() {
                        toolbar_group(ui, |ui| {
                            if ui.button("Copier").clicked() {
                                ui.output_mut(|o| o.copied_text = self.selection_text.clone());
                            }
                            if ui.button("Surligner").clicked() {
                                self.highlight_selection();
                            }
                            if ui.button("Souligner").clicked() {
                                self.underline_selection();
                            }
                            if ui.button("Barrer").clicked() {
                                self.strikeout_selection();
                            }
                            if ui.button("Remplacer…").clicked() {
                                self.open_replace_text_modal();
                            }
                            // Distinct de "Remplacer…" (superposition, ne
                            // touche jamais le flux d'origine) : celui-ci
                            // retire réellement le contenu, voir la doc de
                            // `open_redact_confirm`.
                            if ui
                                .button("Caviarder…")
                                .on_hover_text(
                                    "Retire définitivement le contenu de cette zone \
                                     (contrairement à Remplacer, qui ne fait que le masquer)",
                                )
                                .clicked()
                            {
                                self.open_redact_confirm();
                            }
                        });
                    }

                    toolbar_group(ui, |ui| {
                        with_enabled(ui, has_doc, |ui| {
                            if ui
                                .add(
                                    egui::Button::new("Ajouter texte").selected(self.add_text_mode),
                                )
                                .on_hover_text("Cliquer sur la page pour placer un nouveau texte")
                                .clicked()
                            {
                                self.add_text_mode = !self.add_text_mode;
                            }
                            if self.selected_annotation.is_some()
                                && ui.button("Supprimer l'annotation").clicked()
                            {
                                self.delete_selected_annotation();
                            }
                            // #32 (Sprint 55) : le réglage couleur/opacité
                            // ne s'applique qu'aux annotations dont
                            // `set_annotation_style` sait régénérer
                            // l'apparence (voir sa doc) — pas `/FreeText`,
                            // dont l'apparence encode le texte lui-même.
                            if let Some(selected) = self.selected_annotation {
                                let styleable = self
                                    .annotations
                                    .iter()
                                    .find(|a| a.index == selected)
                                    .is_some_and(|a| {
                                        matches!(
                                            a.subtype.as_str(),
                                            "Highlight" | "Underline" | "StrikeOut"
                                        )
                                    });
                                if styleable && ui.button("Style…").clicked() {
                                    self.open_annotation_style_popup(selected);
                                }
                            }
                        });
                    });

                    if let Some(session) = &self.session {
                        let (can_undo, can_redo) =
                            (session.can_undo_edit(), session.can_redo_edit());
                        toolbar_group(ui, |ui| {
                            with_enabled(ui, can_undo, |ui| {
                                if ui.button("Annuler").clicked() {
                                    self.undo_edit();
                                }
                            });
                            with_enabled(ui, can_redo, |ui| {
                                if ui.button("Rétablir").clicked() {
                                    self.redo_edit();
                                }
                            });
                            if ui.button("Enregistrer").clicked() {
                                self.save_in_place();
                            }
                            // Actions secondaires (peu fréquentes une fois le
                            // document ouvert) regroupées dans un menu déroulant
                            // pour dégager la ligne principale.
                            ui.menu_button("Plus…", |ui| {
                                if ui.button("Exporter le texte…").clicked() {
                                    self.export_text_dialog();
                                    ui.close_menu();
                                }
                                if ui.button("Imprimer…").clicked() {
                                    self.print_document();
                                    ui.close_menu();
                                }
                                if ui.button("Optimiser…").clicked() {
                                    self.export_optimized_dialog();
                                    ui.close_menu();
                                }
                            });
                        });
                    }

                    if let Some(session) = &self.session {
                        ui.weak(
                            session
                                .path()
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy(),
                        );
                    }
                });

                if self.search_bar_open {
                    ui.add_space(4.0);

                    ui.horizontal_wrapped(|ui| {
                        let has_doc = self.session.is_some();
                        with_enabled(ui, has_doc, |ui| {
                            let response = ui.add(
                                egui::TextEdit::singleline(&mut self.search_query)
                                    .id(egui::Id::new(SEARCH_FIELD_ID))
                                    .hint_text("Rechercher dans le document…")
                                    .desired_width(180.0),
                            );
                            let submitted = response.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if ui.button("Rechercher").clicked() || submitted {
                                self.run_search();
                            }
                        });

                        if let Some(results) = &self.search_results {
                            if results.is_empty() {
                                ui.label("Aucun résultat");
                            } else {
                                ui.label(format!(
                                    "{}/{} pages",
                                    self.search_cursor + 1,
                                    results.len()
                                ));
                                if ui
                                    .button("< Précédent")
                                    .on_hover_text("Occurrence précédente")
                                    .clicked()
                                {
                                    self.jump_to_match(-1);
                                }
                                if ui
                                    .button("Suivant >")
                                    .on_hover_text("Occurrence suivante")
                                    .clicked()
                                {
                                    self.jump_to_match(1);
                                }
                            }
                        }

                        if ui.small_button("Fermer").clicked() {
                            self.search_bar_open = false;
                        }
                    });
                }
            });

        if self.show_thumbnails {
            if let Some(clicked) = self.show_thumbnail_panel(ctx) {
                if let Some(session) = &mut self.session {
                    session.goto_page(clicked);
                }
                self.scroll_to_page = Some(clicked);
            }
        }

        if self.show_outline {
            if let Some(clicked) = self.show_outline_panel(ctx) {
                if let Some(session) = &mut self.session {
                    session.goto_page(clicked);
                }
                self.scroll_to_page = Some(clicked);
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(err) = &self.error {
                ui.colored_label(theme::DANGER, err);
                return;
            }
            if self.session.is_none() {
                // Écran de démarrage : un vrai point d'entrée (titre, action
                // principale, rappel du glisser-déposer déjà géré au niveau
                // de `ViewerApp::update`) plutôt qu'une simple ligne de texte
                // gris perdue au milieu de l'écran.
                ui.vertical_centered(|ui| {
                    ui.add_space((ui.available_height() / 2.0 - 110.0).max(24.0));
                    ui.heading(
                        egui::RichText::new("Ouvrez votre premier document")
                            .size(22.0)
                            .color(theme::TEXT_PRIMARY),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("Modifiez, annotez et signez vos PDF simplement.")
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.add_space(20.0);
                    let open_button = egui::Button::new(
                        egui::RichText::new("Ouvrir un PDF")
                            .size(15.0)
                            .color(theme::TEXT_PRIMARY),
                    )
                    .fill(theme::ACCENT)
                    .min_size(egui::vec2(180.0, 38.0))
                    .rounding(egui::Rounding::same(8.0));
                    if ui.add(open_button).clicked() {
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("PDF", &["pdf"])
                            .pick_file()
                        {
                            self.open_path(path);
                        }
                    }
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new("ou déposez un fichier PDF ici")
                            .color(theme::TEXT_SECONDARY)
                            .italics(),
                    );
                });
                return;
            }

            // Molette+Ctrl ou pincement trackpad : `zoom_delta` vaut 1.0 en
            // l'absence de tel geste (simple scroll de la molette, laissé au
            // `ScrollArea` ci-dessous pour le défilement). Sprint 21 (#9) :
            // recentre le défilement autour du curseur plutôt que de laisser
            // le zoom dériver vers le coin haut-gauche — calcule le nouveau
            // décalage de défilement à partir du dernier connu
            // (`last_scroll_offset`/`last_scroll_viewport`, mis à jour à
            // chaque frame par la `ScrollArea` plus bas) et le fait consommer
            // par cette même `ScrollArea` au prochain rendu.
            let zoom_delta = ctx.input(|i| i.zoom_delta());
            if zoom_delta != 1.0 && !self.continuous_scroll {
                let old_zoom = self.zoom;
                self.set_zoom(self.zoom * zoom_delta);
                let new_zoom = self.zoom;
                if let (Some(viewport), Some(hover)) = (
                    self.last_scroll_viewport,
                    ctx.input(|i| i.pointer.hover_pos()),
                ) {
                    if viewport.contains(hover) && old_zoom > 0.0 {
                        let cursor_in_viewport = hover - viewport.min;
                        let content_point_old = self.last_scroll_offset + cursor_in_viewport;
                        let ratio = new_zoom / old_zoom;
                        let new_offset = content_point_old * ratio - cursor_in_viewport;
                        self.pending_scroll_offset = Some(new_offset);
                    }
                }
            } else if zoom_delta != 1.0 {
                self.set_zoom(self.zoom * zoom_delta);
            }

            // ⌘C/Ctrl+C : copie la sélection de texte courante, si non vide
            // (egui traduit déjà le raccourci plateforme en `Event::Copy`).
            if !self.selection_text.is_empty()
                && ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Copy)))
            {
                let text = self.selection_text.clone();
                ctx.output_mut(|o| o.copied_text = text);
            }

            if self.continuous_scroll {
                self.show_continuous_scroll(ui, ctx);
                return;
            }

            if self.fit_width_requested {
                self.fit_width_requested = false;
                self.fit_to_width(ui.available_width());
            }
            if self.fit_page_requested {
                self.fit_page_requested = false;
                self.fit_to_page(ui.available_size());
            }

            self.ensure_texture(ctx);
            self.ensure_highlights();
            self.ensure_annotations();
            self.ensure_form_fields();
            self.ensure_checkbox_fields();
            self.ensure_radio_groups();
            self.ensure_choice_fields();

            // Clonée (bon marché : `TextureHandle` est un handle partagé)
            // pour ne pas garder de prêt sur `self.texture` pendant qu'on
            // met à jour `self.selection_*` plus bas dans la même closure.
            if let Some(texture) = self.texture.clone() {
                let media_box = self
                    .session
                    .as_ref()
                    .and_then(|s| s.current_page_media_box().ok());
                let scale = self.zoom as f64;

                let mut scroll_area = egui::ScrollArea::both();
                if let Some(offset) = self.pending_scroll_offset.take() {
                    scroll_area =
                        scroll_area.scroll_offset(egui::vec2(offset.x.max(0.0), offset.y.max(0.0)));
                }
                let scroll_output = scroll_area.show(ui, |ui| {
                    // `fit_to_exact_size` : la texture est rendue à
                    // `zoom * pixels_per_point` pixels (voir `ensure_texture`)
                    // pour rester nette sur écran Retina, donc affichée plus
                    // grande que sa taille logique voulue si on laissait
                    // `egui` déduire la taille d'affichage de la texture.
                    let mut image = egui::Image::new(&texture).sense(egui::Sense::click_and_drag());
                    if let Some(size) = self.texture_logical_size {
                        image = image.fit_to_exact_size(size);
                    }
                    let response = ui.add(image);

                    if let Some(media_box) = media_box {
                        if !self.highlight_rects.is_empty() {
                            draw_highlights(
                                ui,
                                &response,
                                &self.highlight_rects,
                                media_box,
                                scale,
                                HIGHLIGHT_COLOR,
                            );
                        }

                        if !self.annotations.is_empty() {
                            draw_annotation_outlines(
                                ui,
                                &response,
                                &self.annotations,
                                media_box,
                                scale,
                                self.selected_annotation,
                                self.annotation_drag_preview,
                            );
                        }

                        if !self.form_fields.is_empty() {
                            draw_form_field_outlines(
                                ui,
                                &response,
                                &self.form_fields,
                                media_box,
                                scale,
                            );
                        }

                        if !self.checkbox_fields.is_empty() {
                            draw_checkbox_field_outlines(
                                ui,
                                &response,
                                &self.checkbox_fields,
                                media_box,
                                scale,
                            );
                        }

                        if !self.radio_groups.is_empty() {
                            draw_radio_group_outlines(
                                ui,
                                &response,
                                &self.radio_groups,
                                media_box,
                                scale,
                            );
                        }

                        if !self.choice_fields.is_empty() {
                            draw_choice_field_outlines(
                                ui,
                                &response,
                                &self.choice_fields,
                                media_box,
                                scale,
                            );
                        }

                        // Le mode "📝 Ajouter texte" (#30) intercepte le
                        // simple clic à la place de la sélection/l'annotation
                        // (voir la doc de `handle_add_text_click`) — les deux
                        // usages ne doivent jamais se marcher dessus sur le
                        // même clic. Un clic tombant dans un champ de
                        // formulaire (#Sprint 23), une case à cocher (Sprint
                        // 52), un bouton radio (Sprint 53) ou un champ
                        // liste/menu déroulant (Sprint 54) a priorité sur la
                        // sélection/l'annotation, pour la même raison.
                        if self.add_text_mode {
                            self.handle_add_text_click(&response, media_box, scale);
                        } else if !self.handle_checkbox_field_click(&response, media_box, scale)
                            && !self.handle_radio_group_click(&response, media_box, scale)
                            && !self.handle_choice_field_click(&response, media_box, scale)
                            && !self.handle_form_field_click(&response, media_box, scale)
                        {
                            // Un glissement sur la sélection courante (#32,
                            // déplacement ou poignée de redimensionnement) a
                            // priorité sur la sélection/la sélection de texte
                            // pour le même geste — sinon le même glissement
                            // finirait aussi interprété comme une sélection
                            // de texte sous l'annotation.
                            if !self.handle_annotation_drag(&response, media_box, scale) {
                                self.handle_annotation_click(&response, media_box, scale);
                                self.handle_text_selection(&response, media_box, scale);
                            }
                        }
                        if !self.selection_rects.is_empty() {
                            draw_highlights(
                                ui,
                                &response,
                                &self.selection_rects,
                                media_box,
                                scale,
                                SELECTION_COLOR,
                            );
                        }
                    }
                });
                self.last_scroll_offset = scroll_output.state.offset;
                self.last_scroll_viewport = Some(scroll_output.inner_rect);
            }
        });

        self.show_text_modal(ctx);
        self.show_redact_confirm(ctx);
        self.show_choice_field_popup(ctx);
        self.show_annotation_style_popup(ctx);
        self.show_password_prompt(ctx);

        outcome
    }
}

/// Affiche récursivement une table des matières, avec une indentation par
/// niveau de profondeur. Les entrées sans page résolue (voir
/// `pdf_app::OutlineItem::page_index`, ex. destination nommée non gérée)
/// restent affichées mais ne naviguent nulle part au clic.
/// Lignes du défilement continu dont la texture est gardée en cache : les
/// lignes visibles, plus `margin` de part et d'autre (audit 2026-10-26 #17).
fn continuous_cache_window(visible: &Range<usize>, margin: usize) -> Range<usize> {
    visible.start.saturating_sub(margin)..visible.end.saturating_add(margin)
}

/// Pages du cache du défilement continu à évincer (audit 2026-10-26 #17) —
/// `cached` liste `(indice de page, taille en octets)`. Évince d'abord tout
/// ce qui sort de `continuous_cache_window(visible, margin)`, puis, tant que
/// le total dépasse `max_bytes`, les pages hors écran les plus éloignées des
/// lignes visibles. Une page visible n'est jamais évincée, même au-delà du
/// plafond : elle serait aussitôt redemandée, d'où un clignotement sans fin.
fn continuous_pages_to_evict(
    cached: &[(usize, usize)],
    visible: &Range<usize>,
    margin: usize,
    max_bytes: usize,
) -> Vec<usize> {
    let window = continuous_cache_window(visible, margin);
    let mut evicted = Vec::new();
    let mut kept: Vec<(usize, usize)> = Vec::new();
    for &(index, bytes) in cached {
        if window.contains(&index) {
            kept.push((index, bytes));
        } else {
            evicted.push(index);
        }
    }
    let distance = |index: usize| {
        if index < visible.start {
            visible.start - index
        } else {
            (index + 1).saturating_sub(visible.end)
        }
    };
    // Les plus éloignées en tête ; à distance égale, ordre stable par indice.
    kept.sort_by_key(|&(index, _)| (std::cmp::Reverse(distance(index)), index));
    let mut total: usize = kept.iter().map(|&(_, bytes)| bytes).sum();
    for &(index, bytes) in &kept {
        if total <= max_bytes {
            break;
        }
        if visible.contains(&index) {
            continue;
        }
        evicted.push(index);
        total -= bytes;
    }
    evicted
}

/// Numéro de séquence des impressions, global au processus (audit
/// 2026-10-26 #29) — l'ancien compteur par onglet donnait le même nom de
/// fichier à la première impression de chaque onglet.
static PRINT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Dossier des fichiers temporaires d'impression : un sous-dossier dédié de
/// `$TMPDIR` (propre à l'utilisateur sur macOS), pour ne lister et ne
/// supprimer que nos propres fichiers.
fn print_temp_dir() -> PathBuf {
    std::env::temp_dir().join("papyruspdf-print")
}

/// Nom du fichier temporaire de la `sequence`-ième impression du processus
/// `pid`.
fn print_temp_file_name(pid: u32, sequence: u64) -> String {
    format!("{PRINT_TEMP_PREFIX}{pid}_{sequence}.pdf")
}

/// Écrit `bytes` dans un nouveau fichier temporaire d'impression de `dir` et
/// renvoie son chemin. Création exclusive (`create_new`) : un nom déjà pris
/// (reste d'un ancien processus de même PID) n'est jamais écrasé, on passe
/// au numéro suivant.
fn write_print_temp_file(dir: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let pid = std::process::id();
    for _ in 0..64 {
        let sequence = PRINT_SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1;
        let path = dir.join(print_temp_file_name(pid, sequence));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                if let Err(e) = file.write_all(bytes) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "aucun nom de fichier temporaire d'impression disponible",
    ))
}

/// Fichiers d'impression de `entries` (`(chemin, date de modification)`)
/// à supprimer : ceux qui portent notre préfixe et ont plus de `max_age`.
fn stale_print_files(
    entries: &[(PathBuf, SystemTime)],
    now: SystemTime,
    max_age: std::time::Duration,
) -> Vec<PathBuf> {
    entries
        .iter()
        .filter(|(path, _)| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(PRINT_TEMP_PREFIX) && name.ends_with(".pdf"))
        })
        .filter(|(_, modified)| now.duration_since(*modified).is_ok_and(|age| age > max_age))
        .map(|(path, _)| path.clone())
        .collect()
}

/// Supprime les fichiers d'impression de `dir` plus vieux que `max_age`
/// (audit 2026-10-26 #29) — au démarrage et avant chaque impression. Les
/// erreurs sont ignorées : le nettoyage ne doit jamais empêcher d'imprimer.
fn prune_print_temp_files(dir: &Path, now: SystemTime, max_age: std::time::Duration) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    let entries: Vec<(PathBuf, SystemTime)> = read_dir
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            if !metadata.is_file() {
                return None;
            }
            Some((entry.path(), metadata.modified().ok()?))
        })
        .collect();
    for path in stale_print_files(&entries, now, max_age) {
        let _ = std::fs::remove_file(path);
    }
}

/// Littéral de chaîne AppleScript (guillemets compris) pour `text` : `\` et
/// `"` échappés (audit 2026-10-26 #29 — le chemin était interpolé brut).
fn applescript_string_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn render_outline_items(
    ui: &mut egui::Ui,
    items: &[pdf_app::OutlineItem],
    depth: usize,
    clicked: &mut Option<usize>,
) {
    for item in items {
        ui.horizontal(|ui| {
            ui.add_space(depth as f32 * 12.0);
            if ui.selectable_label(false, &item.title).clicked() {
                if let Some(page) = item.page_index {
                    *clicked = Some(page);
                }
            }
        });
        render_outline_items(ui, &item.children, depth + 1, clicked);
    }
}

/// Dessine les rectangles de surlignage (espace page PDF, origine
/// bas-gauche) par-dessus l'image de la page déjà affichée à `image_response`,
/// en reproduisant la même transformation page->pixmap que `pdf-render`
/// (voir `pdf_render::page_flip_matrix`) : c'est le prix de garder `pdf-ui`
/// indépendant du backend de rendu — cette conversion devra suivre si le
/// calcul de transformation change côté rendu.
fn draw_highlights(
    ui: &egui::Ui,
    image_response: &egui::Response,
    rects: &[pdf_app::MatchRect],
    media_box: [f64; 4],
    scale: f64,
    color: egui::Color32,
) {
    let origin_x = media_box[0];
    let origin_top = media_box[3];
    let painter = ui.painter();
    for rect in rects {
        let min = egui::pos2(
            image_response.rect.min.x + ((rect.x0 - origin_x) * scale) as f32,
            image_response.rect.min.y + ((origin_top - rect.y1) * scale) as f32,
        );
        let max = egui::pos2(
            image_response.rect.min.x + ((rect.x1 - origin_x) * scale) as f32,
            image_response.rect.min.y + ((origin_top - rect.y0) * scale) as f32,
        );
        painter.rect_filled(egui::Rect::from_min_max(min, max), 0.0, color);
    }
}

/// Dessine un contour (pas un remplissage, contrairement à `draw_highlights`)
/// par annotation de `annotations` (Sprint 20, #32) — l'annotation
/// `selected` (le cas échéant) a un trait plus épais pour rester
/// identifiable avant de cliquer "🗑 Supprimer l'annotation".
/// Convertit un rectangle espace page (`[x0 y0 x1 y1]`, origine bas-gauche)
/// en rectangle écran dans le repère de `image_rect` — même transformation
/// que `draw_highlights`/`screen_to_page`, factorisée ici pour être partagée
/// par le dessin du contour, celui des poignées et leur détection de clic
/// (#32).
fn page_rect_to_screen(
    rect: [f64; 4],
    image_rect: egui::Rect,
    media_box: [f64; 4],
    scale: f64,
) -> egui::Rect {
    let origin_x = media_box[0];
    let origin_top = media_box[3];
    let min = egui::pos2(
        image_rect.min.x + ((rect[0] - origin_x) * scale) as f32,
        image_rect.min.y + ((origin_top - rect[3]) * scale) as f32,
    );
    let max = egui::pos2(
        image_rect.min.x + ((rect[2] - origin_x) * scale) as f32,
        image_rect.min.y + ((origin_top - rect[1]) * scale) as f32,
    );
    egui::Rect::from_min_max(min, max)
}

/// Les 4 coins de `rect` associés au `Corner` qu'ils représentent, dans
/// l'ordre où `page_rect_to_screen` les range (`min`/`max` XY, pas
/// nécessairement haut-gauche/bas-droit en espace écran vs page — la page a
/// l'origine en bas, l'écran en haut, donc `rect.min` en écran correspond au
/// coin **haut-gauche** en page).
fn annotation_screen_corners(screen_rect: egui::Rect) -> [(Corner, egui::Pos2); 4] {
    [
        (Corner::TopLeft, screen_rect.min),
        (
            Corner::TopRight,
            egui::pos2(screen_rect.max.x, screen_rect.min.y),
        ),
        (
            Corner::BottomLeft,
            egui::pos2(screen_rect.min.x, screen_rect.max.y),
        ),
        (Corner::BottomRight, screen_rect.max),
    ]
}

/// Calcule le rect espace page d'une annotation en cours de glissement à la
/// position pointeur écran `pos` (#32) — voir `handle_annotation_drag`.
/// Recalculé depuis `start_pointer`/`start_rect` (pas accumulé delta par
/// delta d'une frame à l'autre) pour éviter toute dérive numérique sur un
/// glissement long ; `y` écran croît vers le bas, `y` page vers le haut,
/// d'où le signe opposé entre `dx`/`dy`.
fn compute_annotation_drag_rect(drag: AnnotationDrag, pos: egui::Pos2, scale: f64) -> [f64; 4] {
    match drag {
        AnnotationDrag::Move {
            start_pointer,
            start_rect,
        } => {
            let dx = (pos.x - start_pointer.x) as f64 / scale;
            let dy = (pos.y - start_pointer.y) as f64 / scale;
            [
                start_rect[0] + dx,
                start_rect[1] - dy,
                start_rect[2] + dx,
                start_rect[3] - dy,
            ]
        }
        AnnotationDrag::Resize {
            corner,
            start_pointer,
            start_rect,
        } => {
            let dx = (pos.x - start_pointer.x) as f64 / scale;
            let dy = (pos.y - start_pointer.y) as f64 / scale;
            let [x0, y0, x1, y1] = start_rect;
            let (mut nx0, mut ny0, mut nx1, mut ny1) = (x0, y0, x1, y1);
            match corner {
                Corner::TopLeft => {
                    nx0 = x0 + dx;
                    ny1 = y1 - dy;
                }
                Corner::TopRight => {
                    nx1 = x1 + dx;
                    ny1 = y1 - dy;
                }
                Corner::BottomLeft => {
                    nx0 = x0 + dx;
                    ny0 = y0 - dy;
                }
                Corner::BottomRight => {
                    nx1 = x1 + dx;
                    ny0 = y0 - dy;
                }
            }
            // Empêche un rect dégénéré/inversé si la poignée est glissée
            // au-delà du coin opposé : referme à `ANNOTATION_MIN_SIZE` du
            // côté fixe plutôt que de laisser `x0 > x1`/`y0 > y1`.
            match corner {
                Corner::TopLeft | Corner::BottomLeft => nx0 = nx0.min(x1 - ANNOTATION_MIN_SIZE),
                Corner::TopRight | Corner::BottomRight => nx1 = nx1.max(x0 + ANNOTATION_MIN_SIZE),
            }
            match corner {
                Corner::TopLeft | Corner::TopRight => ny1 = ny1.max(y0 + ANNOTATION_MIN_SIZE),
                Corner::BottomLeft | Corner::BottomRight => ny0 = ny0.min(y1 - ANNOTATION_MIN_SIZE),
            }
            [nx0, ny0, nx1, ny1]
        }
    }
}

fn draw_annotation_outlines(
    ui: &egui::Ui,
    image_response: &egui::Response,
    annotations: &[pdf_app::AnnotationInfo],
    media_box: [f64; 4],
    scale: f64,
    selected: Option<usize>,
    drag_preview: Option<[f64; 4]>,
) {
    let painter = ui.painter();
    for annot in annotations {
        let is_selected = selected == Some(annot.index);
        let rect = if is_selected {
            drag_preview.unwrap_or(annot.rect)
        } else {
            annot.rect
        };
        let screen_rect = page_rect_to_screen(rect, image_response.rect, media_box, scale);
        let width = if is_selected { 2.5_f32 } else { 1.0_f32 };
        painter.rect_stroke(
            screen_rect,
            0.0,
            egui::Stroke::new(width, ANNOTATION_OUTLINE_COLOR),
        );
        if is_selected {
            for (_, corner_pos) in annotation_screen_corners(screen_rect) {
                painter.rect_filled(
                    egui::Rect::from_center_size(
                        corner_pos,
                        egui::vec2(ANNOTATION_HANDLE_HALF * 2.0, ANNOTATION_HANDLE_HALF * 2.0),
                    ),
                    1.0,
                    ANNOTATION_OUTLINE_COLOR,
                );
            }
        }
    }
}

/// Dessine un contour (comme `draw_annotation_outlines`) par champ de
/// formulaire texte de `fields` (Sprint 23) — indique où cliquer pour
/// ouvrir la modale de saisie, sans distinction de sélection (contrairement
/// aux annotations, un champ ne se "sélectionne" pas avant suppression).
fn draw_form_field_outlines(
    ui: &egui::Ui,
    image_response: &egui::Response,
    fields: &[pdf_edit::FormFieldInfo],
    media_box: [f64; 4],
    scale: f64,
) {
    let origin_x = media_box[0];
    let origin_top = media_box[3];
    let painter = ui.painter();
    for field in fields {
        let rect = field.rect;
        let min = egui::pos2(
            image_response.rect.min.x + ((rect[0] - origin_x) * scale) as f32,
            image_response.rect.min.y + ((origin_top - rect[3]) * scale) as f32,
        );
        let max = egui::pos2(
            image_response.rect.min.x + ((rect[2] - origin_x) * scale) as f32,
            image_response.rect.min.y + ((origin_top - rect[1]) * scale) as f32,
        );
        painter.rect_stroke(
            egui::Rect::from_min_max(min, max),
            0.0,
            egui::Stroke::new(1.0_f32, FORM_FIELD_OUTLINE_COLOR),
        );
    }
}

/// Dessine un contour par case à cocher de `fields` (Sprint 52, #43 suite) —
/// comme `draw_form_field_outlines`, mais coché est en plus indiqué par un
/// remplissage translucide (pas de modale à ouvrir pour voir l'état, un clic
/// bascule directement — voir `handle_checkbox_field_click`).
fn draw_checkbox_field_outlines(
    ui: &egui::Ui,
    image_response: &egui::Response,
    fields: &[pdf_edit::CheckboxFieldInfo],
    media_box: [f64; 4],
    scale: f64,
) {
    let painter = ui.painter();
    for field in fields {
        let screen_rect = page_rect_to_screen(field.rect, image_response.rect, media_box, scale);
        if field.checked {
            painter.rect_filled(
                screen_rect,
                1.0,
                CHECKBOX_FIELD_OUTLINE_COLOR.gamma_multiply(0.35),
            );
        }
        painter.rect_stroke(
            screen_rect,
            0.0,
            egui::Stroke::new(1.0_f32, CHECKBOX_FIELD_OUTLINE_COLOR),
        );
    }
}

/// Dessine un contour par option de chaque groupe de `groups` (Sprint 53,
/// #43 suite) — même traitement visuel que `draw_checkbox_field_outlines`
/// (remplissage translucide si sélectionnée), une option à la fois plutôt
/// qu'un seul champ.
fn draw_radio_group_outlines(
    ui: &egui::Ui,
    image_response: &egui::Response,
    groups: &[pdf_edit::RadioGroupInfo],
    media_box: [f64; 4],
    scale: f64,
) {
    let painter = ui.painter();
    for group in groups {
        for option in &group.options {
            let screen_rect =
                page_rect_to_screen(option.rect, image_response.rect, media_box, scale);
            if option.selected {
                painter.rect_filled(
                    screen_rect,
                    1.0,
                    CHECKBOX_FIELD_OUTLINE_COLOR.gamma_multiply(0.35),
                );
            }
            painter.rect_stroke(
                screen_rect,
                0.0,
                egui::Stroke::new(1.0_f32, CHECKBOX_FIELD_OUTLINE_COLOR),
            );
        }
    }
}

/// Dessine un contour par champ liste/menu déroulant de `fields` (Sprint 54,
/// #43 suite) — comme `draw_form_field_outlines`, une seule zone cliquable
/// par champ (pas une par option, contrairement à `draw_radio_group_outlines`)
/// puisqu'un clic ouvre une fenêtre de sélection plutôt que de basculer
/// directement un état.
fn draw_choice_field_outlines(
    ui: &egui::Ui,
    image_response: &egui::Response,
    fields: &[pdf_edit::ChoiceFieldInfo],
    media_box: [f64; 4],
    scale: f64,
) {
    let painter = ui.painter();
    for field in fields {
        let screen_rect = page_rect_to_screen(field.rect, image_response.rect, media_box, scale);
        painter.rect_stroke(
            screen_rect,
            0.0,
            egui::Stroke::new(1.0_f32, FORM_FIELD_OUTLINE_COLOR),
        );
    }
}

/// Convertit une position écran (dans le repère de `image_rect`, le
/// rectangle occupé par l'image de la page) en point d'espace page PDF —
/// inverse de la transformation appliquée par `draw_highlights`.
fn screen_to_page(
    pos: egui::Pos2,
    image_rect: egui::Rect,
    media_box: [f64; 4],
    scale: f64,
) -> (f64, f64) {
    let origin_x = media_box[0];
    let origin_top = media_box[3];
    let page_x = origin_x + (pos.x - image_rect.min.x) as f64 / scale;
    let page_y = origin_top - (pos.y - image_rect.min.y) as f64 / scale;
    (page_x, page_y)
}

/// Application complète — Sprint 49 : porte la liste des onglets ouverts
/// plutôt qu'un unique document (voir `DocumentTab`), ainsi que ce qui est
/// réellement global à l'application : le backend GPU partagé (un seul
/// `Device`/`Queue` `wgpu`, cloné dans chaque onglet à sa création) et la
/// barre de menus native (une seule pour toute l'application, ses commandes
/// sont routées vers l'onglet actif).
/// Fermeture en attente de confirmation de l'utilisateur
/// (AUDIT_FIXES_2026-09-03.md #8) — `ViewerApp::show_pending_close_modal`
/// affiche la modale "Enregistrer / Ne pas enregistrer / Annuler"
/// correspondante à chaque frame tant qu'elle est présente.
enum PendingClose {
    /// Fermer un onglet précis (bouton "×", `⌘W`, ou "Fermer l'onglet" du
    /// menu) — l'onglet à `usize` a des éditions non enregistrées.
    Tab(usize),
    /// Quitter l'application ou fermer la fenêtre (`⌘Q`, "Fermer la
    /// fenêtre", bouton rouge natif) : file des onglets sales restant à
    /// confirmer un par un, dans l'ordre, avant de laisser le processus se
    /// terminer réellement — les indices sont ceux de `ViewerApp::tabs` **au
    /// moment où la file a été construite**, remis à jour à chaque onglet
    /// résolu (voir `resolve_pending_close`).
    Quit(Vec<usize>),
}

/// Application complète — Sprint 49 : porte la liste des onglets ouverts
/// plutôt qu'un unique document (voir `DocumentTab`), ainsi que ce qui est
/// réellement global à l'application : le backend GPU partagé (un seul
/// `Device`/`Queue` `wgpu`, cloné dans chaque onglet à sa création) et la
/// barre de menus native (une seule pour toute l'application, ses commandes
/// sont routées vers l'onglet actif).
struct ViewerApp {
    tabs: Vec<DocumentTab>,
    /// Indice de l'onglet actuellement affiché dans `tabs` — toujours valide
    /// (`tabs` n'est jamais vide, voir `close_active_tab`).
    active: usize,
    gpu: Option<pdf_render_gpu::GpuRenderer>,
    /// Barre de menus native macOS (Sprint 11-12, sprint.md) — `None` sur
    /// les plateformes non macOS ou si l'installation a échoué, auquel cas
    /// seuls la barre d'outils `egui` et le glisser-déposer restent
    /// utilisables pour ouvrir un fichier.
    #[cfg(target_os = "macos")]
    native_menu: Option<NativeMenu>,
    /// Voir `PendingClose` — `None` la plupart du temps, tant qu'aucune
    /// fermeture ne bute sur des éditions non enregistrées.
    pending_close: Option<PendingClose>,
    /// Thème courant (audit 2026-10-26 #41) — seule source de vérité pour le
    /// thème `egui` et l'apparence AppKit, voir `toggle_dark_mode`.
    dark_mode: bool,
}

impl ViewerApp {
    fn new(initial_path: Option<PathBuf>, gpu: Option<pdf_render_gpu::GpuRenderer>) -> Self {
        Self {
            tabs: vec![DocumentTab::new(initial_path, gpu.clone())],
            active: 0,
            gpu,
            #[cfg(target_os = "macos")]
            native_menu: None,
            pending_close: None,
            dark_mode: INITIAL_DARK_MODE,
        }
    }

    /// "Affichage > Basculer le mode sombre" : bascule `dark_mode` et
    /// l'applique au thème `egui` et, sur macOS, à l'apparence AppKit.
    fn toggle_dark_mode(&mut self, ctx: &egui::Context) {
        self.dark_mode = !self.dark_mode;
        apply_theme(ctx, self.dark_mode);
        #[cfg(target_os = "macos")]
        if let Some(mtm) = objc2::MainThreadMarker::new() {
            native_menu::set_dark_mode(mtm, self.dark_mode);
        }
    }

    /// Demande de fermeture de la fenêtre (bouton rouge, `⇧⌘W`) : renvoie
    /// `true` s'il faut l'annuler (`ViewportCommand::CancelClose`).
    ///
    /// Audit 2026-10-26 #16 : `eframe` ferme la fenêtre à **chaque** demande
    /// qui n'est pas suivie d'un `CancelClose` dans la même frame — y
    /// compris quand la modale « non enregistré » est déjà affichée (⌘Q puis
    /// bouton rouge). Il faut donc annuler aussi dans ce cas, pas seulement
    /// quand `request_quit` ouvre une nouvelle file de confirmations.
    fn should_cancel_close_request(&mut self) -> bool {
        self.pending_close.is_some() || !self.request_quit()
    }

    /// Ouvre `path` dans un **nouvel** onglet et le rend actif — jamais dans
    /// l'onglet actuellement affiché (voir la doc de module sur
    /// `DocumentTabOutcome`).
    fn open_new_tab(&mut self, path: PathBuf) {
        let tab = DocumentTab::new(Some(path), self.gpu.clone());
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
    }

    /// "Fichier > Fermer l'onglet" (`⌘W`, Sprint 49) : ferme l'onglet actif
    /// — voir `close_tab` (identique, `self.active` n'est qu'un cas
    /// particulier de `index`).
    fn close_active_tab(&mut self) {
        self.close_tab(self.active);
    }

    /// Ferme l'onglet `index` (bouton "×" de la barre d'onglets, `⌘W`,
    /// "Fermer l'onglet" du menu) — si l'onglet a des éditions non
    /// enregistrées, ouvre d'abord une invite de confirmation
    /// (AUDIT_FIXES_2026-09-03.md #8) plutôt que de perdre les modifications
    /// silencieusement ; voir `show_pending_close_modal`.
    fn close_tab(&mut self, index: usize) {
        if self.pending_close.is_some() {
            // Une confirmation est déjà en cours (ex. Quitter en train de
            // dérouler sa file d'onglets sales) : ne pas en empiler une
            // deuxième par-dessus.
            return;
        }
        if self.tabs[index].is_dirty() {
            self.pending_close = Some(PendingClose::Tab(index));
        } else {
            self.close_tab_now(index);
        }
    }

    /// Retire réellement l'onglet `index` de `tabs`, sans passer par la
    /// confirmation de `close_tab` — utilisé une fois qu'elle est déjà
    /// résolue (ou inutile, onglet propre). Si c'était le dernier onglet, le
    /// remplace par un onglet vide plutôt que de fermer la fenêtre — `tabs`
    /// ne doit jamais être vide (simplification délibérée : fermer la
    /// fenêtre elle-même reste possible via `⇧⌘W`, "Fermer la fenêtre",
    /// `performClose:`).
    fn close_tab_now(&mut self, index: usize) {
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.tabs.push(DocumentTab::new(None, self.gpu.clone()));
            self.active = 0;
        } else if index < self.active {
            self.active -= 1;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
    }

    /// Indices (dans `tabs`) des onglets ayant des éditions non
    /// enregistrées, dans l'ordre — utilisé pour amorcer `PendingClose::Quit`
    /// quand l'utilisateur quitte l'application ou ferme la fenêtre.
    fn dirty_tab_indices(&self) -> Vec<usize> {
        self.tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.is_dirty())
            .map(|(i, _)| i)
            .collect()
    }

    /// Point d'entrée commun à "Quitter" (`⌘Q`) et à la fermeture de la
    /// fenêtre (bouton rouge natif, `⇧⌘W`) : s'il reste des onglets sales,
    /// ouvre la file de confirmations (`PendingClose::Quit`) plutôt que de
    /// laisser le processus se terminer immédiatement. Renvoie `true` si la
    /// terminaison peut se poursuivre tout de suite (rien à confirmer).
    fn request_quit(&mut self) -> bool {
        if self.pending_close.is_some() {
            return false;
        }
        let dirty = self.dirty_tab_indices();
        if dirty.is_empty() {
            true
        } else {
            self.pending_close = Some(PendingClose::Quit(dirty));
            false
        }
    }

    /// Une fois l'onglet `index` résolu (sauvegardé ou modifications
    /// abandonnées) par `show_pending_close_modal` : le ferme réellement, et
    /// si `pending_close` était `Quit`, avance la file — la termine
    /// (`std::process::exit`) si c'était le dernier onglet sale.
    fn resolve_pending_close(&mut self, index: usize) {
        let next_queue = match self.pending_close.take() {
            Some(PendingClose::Quit(mut queue)) => {
                queue.retain(|&i| i != index);
                // Les indices restants pointaient dans `tabs` avant le
                // retrait ci-dessous : ceux après `index` doivent reculer
                // d'un cran pour continuer à désigner le même onglet.
                for q in queue.iter_mut() {
                    if *q > index {
                        *q -= 1;
                    }
                }
                Some(queue)
            }
            _ => None,
        };
        self.close_tab_now(index);
        match next_queue {
            Some(queue) if queue.is_empty() => std::process::exit(0),
            Some(queue) => self.pending_close = Some(PendingClose::Quit(queue)),
            None => {}
        }
    }

    /// Affiche, tant que `pending_close` est renseigné, la modale
    /// "Enregistrer / Ne pas enregistrer / Annuler" pour l'onglet concerné —
    /// bloque la frame suivante de la même façon qu'une vraie boîte de
    /// dialogue système (aucune autre interaction utile tant qu'elle est
    /// affichée, mais rien n'empêche techniquement de cliquer ailleurs,
    /// limite acceptée d'une modale `egui` plutôt qu'une vraie `NSAlert`).
    fn show_pending_close_modal(&mut self, ctx: &egui::Context) {
        let index = match &self.pending_close {
            Some(PendingClose::Tab(i)) => *i,
            Some(PendingClose::Quit(queue)) => match queue.first() {
                Some(i) => *i,
                None => {
                    // File vide : ne devrait pas arriver (`resolve_pending_close`
                    // termine le processus dès que la file se vide), mais
                    // par sécurité ne pas rester bloqué sur une modale sans
                    // onglet à montrer.
                    self.pending_close = None;
                    return;
                }
            },
            None => return,
        };

        let name = self.tabs[index].title();
        let mut action: Option<u8> = None; // 0 = annuler, 1 = ne pas enregistrer, 2 = enregistrer
        egui::Window::new("unsaved_changes_modal")
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.heading("Modifications non enregistrées");
                ui.label(format!(
                    "« {name} » contient des modifications non enregistrées. \
                     Voulez-vous les enregistrer avant de fermer ?"
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Ne pas enregistrer").clicked() {
                        action = Some(1);
                    }
                    if ui.button("Annuler").clicked() {
                        action = Some(0);
                    }
                    if ui.button("Enregistrer").clicked() {
                        action = Some(2);
                    }
                });
            });

        match action {
            Some(0) => self.pending_close = None,
            Some(1) => self.resolve_pending_close(index),
            Some(2) => {
                self.tabs[index].save_in_place();
                if self.tabs[index].is_dirty() {
                    // `save_in_place` a déjà posé son propre message dans
                    // `tab.error` ; ne pas fermer sur un échec, mais ne pas
                    // non plus laisser la modale ouverte par-dessus ce
                    // message pour ne pas empiler deux façons de signaler
                    // la même erreur.
                    self.pending_close = None;
                } else {
                    self.resolve_pending_close(index);
                }
            }
            _ => {}
        }
    }

    /// Barre d'onglets (Sprint 49) : un onglet par document ouvert (titre =
    /// nom de fichier), un bouton "×" pour le fermer, et un bouton "+" pour
    /// en ouvrir un nouveau. Toujours affichée, même avec un seul onglet —
    /// évite un changement de disposition surprenant dès qu'un deuxième
    /// onglet s'ouvre.
    fn show_tab_bar(&mut self, ctx: &egui::Context) {
        let mut switch_to = None;
        let mut close_index = None;
        let mut new_tab_path = None;

        egui::TopBottomPanel::top("tab_bar").show(ctx, |ui| {
            egui::ScrollArea::horizontal()
                .id_salt("tab_bar_scroll")
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (index, tab) in self.tabs.iter().enumerate() {
                            ui.group(|ui| {
                                if ui
                                    .selectable_label(index == self.active, tab.title())
                                    .clicked()
                                {
                                    switch_to = Some(index);
                                }
                                if ui
                                    .small_button("×")
                                    .on_hover_text("Fermer l'onglet")
                                    .clicked()
                                {
                                    close_index = Some(index);
                                }
                            });
                        }
                        if ui.button("+").on_hover_text("Nouvel onglet").clicked() {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("PDF", &["pdf"])
                                .pick_file()
                            {
                                new_tab_path = Some(path);
                            }
                        }
                    });
                });
        });

        if let Some(index) = switch_to {
            self.active = index;
        }
        if let Some(index) = close_index {
            self.close_tab(index);
        }
        if let Some(path) = new_tab_path {
            self.open_new_tab(path);
        }
    }
}

impl eframe::App for ViewerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Installée ici (première frame seulement) plutôt que dans le
        // callback de création de `main` : à ce stade, la boucle
        // d'événements `winit`/AppKit a fini son propre démarrage (qui
        // installe un menu par défaut), donc la nôtre ne se fait plus
        // écraser — voir la doc de `main` et `NativeMenu::install`.
        #[cfg(target_os = "macos")]
        if self.native_menu.is_none() {
            if let Some(mtm) = objc2::MainThreadMarker::new() {
                let repaint_ctx = ctx.clone();
                self.native_menu = Some(NativeMenu::install(mtm, self.dark_mode, move || {
                    repaint_ctx.request_repaint()
                }));
            }
        }

        // Commandes émises par la barre de menus native depuis la dernière
        // frame (voir `native_menu.rs`) — traitées ici plutôt que dans le
        // callback Objective-C lui-même, pour ne coupler `MenuTarget` qu'à
        // un canal MPSC plutôt qu'à l'état `egui`. Routées vers l'onglet
        // actif, sauf `OpenDocument`/`CloseTab` qui agissent sur la liste
        // d'onglets elle-même (Sprint 49). Sur les plateformes non macOS,
        // il n'y a pas de menu natif : ouverture/enregistrement/impression
        // restent accessibles via la barre d'outils `egui`.
        #[cfg(target_os = "macos")]
        let commands = self
            .native_menu
            .as_ref()
            .map(NativeMenu::drain_commands)
            .unwrap_or_default();
        #[cfg(target_os = "macos")]
        {
            for cmd in commands {
                match cmd {
                    MenuCommand::OpenDocument => {
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("PDF", &["pdf"])
                            .pick_file()
                        {
                            self.open_new_tab(path);
                        }
                    }
                    MenuCommand::CloseTab => self.close_active_tab(),
                    MenuCommand::ExportCopyAs => self.tabs[self.active].export_copy_as(),
                    MenuCommand::ToggleDarkMode => self.toggle_dark_mode(ctx),
                    MenuCommand::Save => self.tabs[self.active].save_in_place(),
                    MenuCommand::Undo => self.tabs[self.active].undo_edit(),
                    MenuCommand::Redo => self.tabs[self.active].redo_edit(),
                    MenuCommand::Print => self.tabs[self.active].print_document(),
                    // AUDIT_FIXES_2026-09-03.md #8 : ne pas laisser
                    // `terminate:` faire disparaître le processus sans
                    // vérifier les éditions non enregistrées (voir la doc de
                    // `MenuCommand::Quit`).
                    MenuCommand::Quit => {
                        if self.request_quit() {
                            std::process::exit(0);
                        }
                    }
                }
            }
        }

        // Bouton rouge natif / `⇧⌘W` ("Fermer la fenêtre") : `eframe`
        // expose la demande de fermeture via `viewport().close_requested()`
        // *avant* qu'elle ne soit honorée, ce qui laisse le temps de
        // l'annuler (`ViewportCommand::CancelClose`) s'il reste des éditions
        // non enregistrées, le temps de les confirmer une par une comme pour
        // "Quitter" (AUDIT_FIXES_2026-09-03.md #8).
        // Si `request_quit()` renvoie `true` (rien à confirmer), la fermeture
        // demandée par l'OS est laissée suivre son cours normalement — pas
        // besoin de `CancelClose`, ni de `std::process::exit` (la fenêtre se
        // ferme d'elle-même).
        // Audit 2026-10-26 #16 : annuler aussi quand une confirmation est
        // déjà en cours, voir `should_cancel_close_request`.
        if ctx.input(|i| i.viewport().close_requested()) && self.should_cancel_close_request() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }

        // Glisser-déposer un fichier PDF sur la fenêtre (`egui` expose déjà
        // les fichiers déposés via l'événement natif `NSWindow`/`winit` sans
        // code Objective-C supplémentaire) : ouvre un nouvel onglet, comme
        // "Ouvrir…" (Sprint 49) plutôt que de remplacer l'onglet actif.
        let dropped_path = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()));
        if let Some(path) = dropped_path {
            self.open_new_tab(path);
        }

        self.show_tab_bar(ctx);

        let outcome = self.tabs[self.active].update_content(ctx);
        if let Some(path) = outcome.open_in_new_tab {
            self.open_new_tab(path);
        }

        self.show_pending_close_modal(ctx);

        // Audit 2026-10-26 #30 : `applicationShouldTerminate:` (Dock,
        // déconnexion) répond hors de toute frame et a besoin de savoir s'il
        // y a quelque chose à protéger — mis à jour en fin de frame, après
        // les éditions éventuelles de celle-ci.
        #[cfg(target_os = "macos")]
        native_menu::set_has_unsaved_changes(self.tabs.iter().any(DocumentTab::is_dirty));
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    /// Vérifie, sans fenêtre ni session graphique (juste `egui::Context` en
    /// mémoire), que des groupes de boutons construits avec `toolbar_group`
    /// passent réellement à la ligne suivante dans une largeur étroite,
    /// plutôt que de déborder silencieusement hors de la zone visible —
    /// exactement le bug rapporté (une carte `Frame` imbriquée dans
    /// `ui.horizontal(...)` ne déclenchait jamais de retour à la ligne, voir
    /// la doc de `toolbar_group`). Remplace une vérification à l'écran
    /// impossible à faire de façon fiable et respectueuse de la vie privée
    /// depuis cet environnement (pas de fenêtre isolée disponible).
    #[test]
    fn toolbar_groups_wrap_within_a_narrow_width() {
        let ctx = egui::Context::default();
        let narrow_width = 300.0;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(narrow_width, 600.0),
            )),
            ..Default::default()
        };

        let mut row_tops = std::collections::BTreeSet::new();
        let mut max_right = 0.0f32;

        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for group in 0..6 {
                        toolbar_group(ui, |ui| {
                            for item in 0..3 {
                                let response = ui.button(format!("Item {group}-{item}"));
                                row_tops.insert(response.rect.top() as i32);
                                max_right = max_right.max(response.rect.right());
                            }
                        });
                    }
                });
            });
        });

        assert!(
            row_tops.len() > 1,
            "les groupes auraient dû se répartir sur plusieurs lignes dans {narrow_width}px de large, tout est resté sur une seule ligne (tops observés : {row_tops:?})"
        );
        assert!(
            max_right <= narrow_width + 1.0,
            "du contenu déborde de la largeur disponible : {max_right} > {narrow_width}"
        );
    }

    /// Comme ci-dessus, mais sur le **vrai** `DocumentTab::update_content`
    /// plutôt qu'une reconstitution simplifiée — un utilisateur a rapporté
    /// un débordement persistant (le bouton "Rechercher" se retrouvant
    /// compressé en une colonne d'une lettre par ligne) que le test
    /// synthétique ci-dessus ne capturait pas, exactement le genre d'écart
    /// entre "le principe marche" et "le vrai code marche" que seul un test
    /// sur le code réel peut détecter. Sans document ouvert (`DocumentTab::new`
    /// avec aucun chemin), la plupart des chemins de rendu coûteux
    /// (miniatures, page courante, GPU) sont déjà court-circuités par
    /// `has_doc == false`, donc ce test tourne sans session graphique ni GPU.
    #[test]
    fn real_toolbar_never_paints_outside_a_narrow_window() {
        let ctx = egui::Context::default();
        for width in [804.0_f32, 480.0, 320.0] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 700.0),
                )),
                ..Default::default()
            };

            let mut tab = DocumentTab::new(None, None);
            let output = ctx.run(input, |ctx| {
                let _ = tab.update_content(ctx);
            });

            let mut max_right = 0.0f32;
            let mut offender = None;
            for clipped in &output.shapes {
                if let Some(rect) = clipped
                    .shape
                    .visual_bounding_rect()
                    .is_finite()
                    .then(|| clipped.shape.visual_bounding_rect())
                {
                    if rect.right() > max_right {
                        max_right = rect.right();
                        offender = Some(rect);
                    }
                }
            }

            assert!(
                max_right <= width + 1.0,
                "à {width}px de large, du contenu réel de la barre d'outils déborde jusqu'à x={max_right} (rect fautif : {offender:?})"
            );
        }
    }

    /// Même vérification qu'au-dessus, mais avec un document réellement
    /// ouvert : `has_doc == true` active des groupes supplémentaires
    /// (navigation de page, zoom, annuler/rétablir/enregistrer/menu "Plus…",
    /// nom de fichier) qui restent masqués/désactivés dans le test précédent
    /// — sans backend GPU (`gpu: None`), le rendu de page retombe sur le
    /// chemin CPU (`pdf-render`), donc pas besoin d'une session graphique.
    #[test]
    fn real_toolbar_with_open_document_never_paints_outside_a_narrow_window() {
        let ctx = egui::Context::default();
        let fixture = std::path::Path::new("../pdf-core/tests/fixtures/minimal.pdf");
        assert!(fixture.exists(), "fixture manquante : {fixture:?}");

        for width in [804.0_f32, 480.0, 320.0] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 700.0),
                )),
                ..Default::default()
            };

            let mut tab = DocumentTab::new(Some(fixture.to_path_buf()), None);
            assert!(
                tab.session.is_some(),
                "le fixture aurait dû s'ouvrir sans erreur"
            );
            let output = ctx.run(input, |ctx| {
                let _ = tab.update_content(ctx);
            });

            // Limité aux formes bornées par la `TopBottomPanel` de la barre
            // d'outils (son `clip_rect` reste confiné à sa propre hauteur,
            // courte) — la page PDF elle-même, rendue dans le `CentralPanel`
            // en dessous (`clip_rect` s'étendant jusqu'au bas de la fenêtre),
            // fait légitimement plus large que la fenêtre à 100% de zoom
            // (612pt pour `minimal.pdf`) : son propre défilement horizontal
            // gère ce cas, ce n'est pas le bug de barre d'outils recherché
            // ici.
            const TOOLBAR_CLIP_HEIGHT_LIMIT: f32 = 250.0;
            let mut max_right = 0.0f32;
            let mut offender = None;
            for clipped in &output.shapes {
                if clipped.clip_rect.bottom() >= TOOLBAR_CLIP_HEIGHT_LIMIT {
                    continue;
                }
                let rect = clipped.shape.visual_bounding_rect();
                if !rect.is_finite() {
                    continue;
                }
                if rect.right() > max_right {
                    max_right = rect.right();
                    offender = Some(rect);
                }
            }

            assert!(
                max_right <= width + 1.0,
                "avec un document ouvert, à {width}px de large, la barre d'outils déborde jusqu'à x={max_right} (rect fautif : {offender:?})"
            );
        }
    }

    /// AUDIT_FIXES_2026-09-03.md #13 : le panneau de miniatures ne doit
    /// demander le rendu que des pages réellement visibles au premier
    /// affichage, pas de tout le document — sur un document de 60 pages,
    /// bien moins de 15 devraient tenir dans une fenêtre de 700px de haut à
    /// la petite échelle des miniatures (`THUMBNAIL_SCALE`).
    #[test]
    fn thumbnail_panel_only_requests_visible_pages_on_first_show() {
        let ctx = egui::Context::default();
        let fixture = std::path::Path::new("../pdf-core/tests/fixtures/large_60_pages.pdf");
        assert!(fixture.exists(), "fixture manquante : {fixture:?}");

        let mut tab = DocumentTab::new(Some(fixture.to_path_buf()), None);
        assert!(
            tab.session.is_some(),
            "le fixture aurait dû s'ouvrir sans erreur"
        );
        assert_eq!(tab.session.as_ref().unwrap().page_count(), 60);
        tab.show_thumbnails = true;

        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 700.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            let _ = tab.update_content(ctx);
        });

        let thumbnail_requests = tab
            .background_requested
            .iter()
            .filter(|(kind, ..)| *kind == RenderKind::Thumbnail)
            .count();
        assert!(
            thumbnail_requests <= 15,
            "expected only the visible rows to be requested, got {thumbnail_requests} \
             thumbnail render requests for a 60-page document"
        );
    }
}

#[cfg(test)]
mod audit_2026_10_26_tests {
    use super::*;
    use std::time::Duration;

    const MIB: usize = 1024 * 1024;

    fn sorted(mut v: Vec<usize>) -> Vec<usize> {
        v.sort_unstable();
        v
    }

    /// #17 : tout ce qui sort de la fenêtre « visibles ± marge » est évincé.
    #[test]
    fn continuous_cache_evicts_pages_outside_the_window() {
        let cached: Vec<(usize, usize)> = (0..1000).map(|i| (i, MIB)).collect();
        let evicted = continuous_pages_to_evict(&cached, &(500..502), 2, usize::MAX);
        assert_eq!(evicted.len(), 1000 - 6);
        let kept: Vec<usize> = (0..1000).filter(|i| !evicted.contains(i)).collect();
        assert_eq!(kept, vec![498, 499, 500, 501, 502, 503]);
    }

    /// #17 : sur l'onglet lui-même, l'éviction retire les textures hors
    /// fenêtre et oublie leurs requêtes (pour pouvoir les redemander).
    #[test]
    fn tab_evicts_continuous_textures_and_forgets_their_requests() {
        let ctx = egui::Context::default();
        let mut tab = DocumentTab::new(None, None);
        for index in 0..60 {
            let image = egui::ColorImage::new([2, 2], egui::Color32::WHITE);
            let texture = ctx.load_texture(format!("t{index}"), image, Default::default());
            tab.page_textures.insert(index, texture);
            tab.background_requested
                .insert((RenderKind::ContinuousPage, index, 1000));
        }
        tab.background_requested
            .insert((RenderKind::Thumbnail, 0, 150));
        tab.continuous_visible_rows = Some(30..32);
        tab.evict_continuous_pages();

        let kept = sorted(tab.page_textures.keys().copied().collect());
        assert_eq!(kept, (28..34).collect::<Vec<_>>());
        let still_requested = sorted(
            tab.background_requested
                .iter()
                .filter(|(kind, ..)| *kind == RenderKind::ContinuousPage)
                .map(|&(_, index, _)| index)
                .collect(),
        );
        assert_eq!(still_requested, kept);
        assert!(tab
            .background_requested
            .contains(&(RenderKind::Thumbnail, 0, 150)));
    }

    #[test]
    fn continuous_cache_window_saturates_at_the_start() {
        assert_eq!(continuous_cache_window(&(0..3), 2), 0..5);
        assert_eq!(continuous_cache_window(&(1..2), 5), 0..7);
    }

    /// #17 : au-delà du plafond en octets, les pages hors écran les plus
    /// éloignées partent d'abord.
    #[test]
    fn continuous_cache_byte_cap_evicts_farthest_offscreen_pages_first() {
        let cached: Vec<(usize, usize)> = (8..=13).map(|i| (i, 100 * MIB)).collect();
        // Visibles 10..12 (deux pages), fenêtre 8..14 : 600 Mo en cache,
        // plafond 350 Mo -> il faut en retirer trois, 8 et 13 (distance 2)
        // puis 9 (distance 1, plus petit indice d'abord à distance égale).
        let evicted = continuous_pages_to_evict(&cached, &(10..12), 2, 350 * MIB);
        assert_eq!(sorted(evicted), vec![8, 9, 13]);
    }

    /// #17 : une page visible n'est jamais évincée, même au-delà du plafond.
    #[test]
    fn continuous_cache_never_evicts_visible_pages() {
        let cached = vec![(4, 400 * MIB), (5, 400 * MIB), (6, 10 * MIB)];
        let evicted = continuous_pages_to_evict(&cached, &(4..6), 1, 100 * MIB);
        assert_eq!(evicted, vec![6]);
    }

    #[test]
    fn continuous_cache_keeps_everything_under_the_cap() {
        let cached = vec![(3, MIB), (4, MIB), (5, MIB)];
        assert!(continuous_pages_to_evict(&cached, &(4..5), 1, 10 * MIB).is_empty());
    }

    /// #29 : deux impressions (même depuis deux onglets) n'obtiennent jamais
    /// le même fichier, et aucun fichier existant n'est écrasé.
    #[test]
    fn print_temp_files_are_unique_and_never_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "papyruspdf-print-test-unique-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        // Fichier déjà présent au prochain nom (reste d'un ancien processus
        // de même PID) : il doit être sauté, pas écrasé.
        std::fs::create_dir_all(&dir).unwrap();
        let next = PRINT_SEQUENCE.load(Ordering::Relaxed) + 1;
        let squatted = dir.join(print_temp_file_name(std::process::id(), next));
        std::fs::write(&squatted, b"old").unwrap();

        let a = write_print_temp_file(&dir, b"tab A").unwrap();
        let b = write_print_temp_file(&dir, b"tab B").unwrap();
        assert_ne!(a, b);
        assert_ne!(a, squatted);
        assert_eq!(std::fs::read(&a).unwrap(), b"tab A");
        assert_eq!(std::fs::read(&b).unwrap(), b"tab B");
        assert_eq!(std::fs::read(&squatted).unwrap(), b"old");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stale_print_files_only_selects_old_files_with_our_prefix() {
        let now = SystemTime::now();
        let old = now - Duration::from_secs(2 * 3600);
        let recent = now - Duration::from_secs(60);
        let entries = vec![
            (PathBuf::from("/t/papyruspdf_print_1_1.pdf"), old),
            (PathBuf::from("/t/papyruspdf_print_1_2.pdf"), recent),
            (PathBuf::from("/t/someone_else.pdf"), old),
            (PathBuf::from("/t/papyruspdf_print_notes.txt"), old),
        ];
        assert_eq!(
            stale_print_files(&entries, now, Duration::from_secs(3600)),
            vec![PathBuf::from("/t/papyruspdf_print_1_1.pdf")]
        );
    }

    /// #29 : nettoyage réel sur disque.
    #[test]
    fn prune_print_temp_files_removes_only_stale_files() {
        let dir = std::env::temp_dir().join(format!(
            "papyruspdf-print-test-prune-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stale = dir.join(print_temp_file_name(1, 1));
        let fresh = dir.join(print_temp_file_name(1, 2));
        let foreign = dir.join("keep_me.pdf");
        for path in [&stale, &fresh, &foreign] {
            std::fs::write(path, b"x").unwrap();
        }
        let two_hours_ago = SystemTime::now() - Duration::from_secs(2 * 3600);
        for path in [&stale, &foreign] {
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(two_hours_ago)
                .unwrap();
        }
        prune_print_temp_files(&dir, SystemTime::now(), PRINT_TEMP_MAX_AGE);
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(foreign.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn applescript_literal_escapes_backslashes_and_quotes() {
        assert_eq!(applescript_string_literal("/tmp/a.pdf"), "\"/tmp/a.pdf\"");
        assert_eq!(
            applescript_string_literal(r#"/tmp/x" & do shell script "rm\"#),
            r#""/tmp/x\" & do shell script \"rm\\""#
        );
    }

    /// #41 : le thème `egui` appliqué au démarrage et l'état de bascule
    /// partent du même mode, donc le premier clic change vraiment le thème.
    #[test]
    fn first_dark_mode_toggle_changes_the_theme() {
        let ctx = egui::Context::default();
        apply_theme(&ctx, INITIAL_DARK_MODE);
        let mut app = ViewerApp::new(None, None);
        assert_eq!(app.dark_mode, INITIAL_DARK_MODE);
        assert_eq!(ctx.style().visuals.dark_mode, INITIAL_DARK_MODE);

        app.toggle_dark_mode(&ctx);
        assert_eq!(app.dark_mode, !INITIAL_DARK_MODE);
        assert_eq!(ctx.style().visuals.dark_mode, !INITIAL_DARK_MODE);

        app.toggle_dark_mode(&ctx);
        assert_eq!(ctx.style().visuals.dark_mode, INITIAL_DARK_MODE);
    }

    /// #16 : une demande de fermeture de fenêtre pendant que la modale
    /// « non enregistré » est affichée doit être annulée, et ne pas
    /// remplacer la file de confirmations en cours.
    #[test]
    fn close_request_is_cancelled_while_the_unsaved_modal_is_open() {
        let mut app = ViewerApp::new(None, None);
        app.pending_close = Some(PendingClose::Quit(vec![0]));
        assert!(app.should_cancel_close_request());
        assert!(matches!(app.pending_close, Some(PendingClose::Quit(ref q)) if q == &[0]));

        app.pending_close = Some(PendingClose::Tab(0));
        assert!(app.should_cancel_close_request());
        assert!(matches!(app.pending_close, Some(PendingClose::Tab(0))));
    }

    /// Attend (au plus 20 s) qu'une sortie du thread de rendu de `tab`
    /// soit traitée par `drain_background_renders`.
    fn drain_until(
        tab: &mut DocumentTab,
        ctx: &egui::Context,
        done: impl Fn(&DocumentTab) -> bool,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !done(tab) && std::time::Instant::now() < deadline {
            tab.drain_background_renders(ctx);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// #31 : un PDF chiffré ouvert avec son mot de passe produit bien des
    /// miniatures (le mot de passe est transmis au thread de rendu).
    #[test]
    fn encrypted_document_thumbnails_render_after_password_entry() {
        let ctx = egui::Context::default();
        let fixture = Path::new("../pdf-core/tests/fixtures/encrypted_user_password.pdf");
        let mut tab = DocumentTab::new(Some(fixture.to_path_buf()), None);
        assert!(tab.session.is_none());
        assert!(tab.password_prompt.is_some());

        tab.submit_password(fixture, "secret123");
        assert!(tab.session.is_some());
        assert!(tab.ensure_thumbnail(0, &ctx).is_none());
        drain_until(&mut tab, &ctx, |tab| {
            tab.thumbnails.contains_key(&0) || tab.background_error.is_some()
        });
        assert_eq!(tab.background_error, None);
        assert!(tab.thumbnails.contains_key(&0));

        // Ouvrir un autre fichier efface le mot de passe gardé.
        tab.open_path(PathBuf::from(
            "../pdf-core/tests/fixtures/large_60_pages.pdf",
        ));
        assert!(tab.document_password.is_empty());
    }

    /// #31 : si le thread de rendu ne peut pas ouvrir le document, l'onglet
    /// l'apprend et l'affiche au lieu d'une liste vide sans fin.
    #[test]
    fn background_open_failure_is_reported_to_the_tab() {
        let ctx = egui::Context::default();
        let fixture = Path::new("../pdf-core/tests/fixtures/encrypted_user_password.pdf");
        let mut tab = DocumentTab::new(None, None);
        tab.submit_password(fixture, "secret123");
        assert!(tab.session.is_some());
        // Simule l'ancien comportement : octets envoyés sans le mot de passe.
        tab.document_password.clear();
        tab.refresh_render_worker_document();
        drain_until(&mut tab, &ctx, |tab| tab.background_error.is_some());
        assert!(tab.background_error.is_some());
    }

    /// Sans édition en attente, la fenêtre se ferme normalement.
    #[test]
    fn close_request_proceeds_without_unsaved_changes() {
        let mut app = ViewerApp::new(None, None);
        assert!(!app.should_cancel_close_request());
        assert!(app.pending_close.is_none());
    }
}
