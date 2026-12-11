//! Menu natif macOS (Sprint 11-12, sprint.md) — construit une vraie
//! `NSMenu` (barre de menus système), pas une barre de menus dessinée par
//! `egui`. Décision de dépendance actée dans sprint.md : `objc2` +
//! `objc2-app-kit`/`objc2-foundation` plutôt que `cacao`.
//!
//! Deux catégories d'items :
//! - Actions **standard AppKit** (Quitter, Fermer, Réduire, Zoomer, Plein
//!   écran) : cible `None` (`nil`), le sélecteur est envoyé le long de la
//!   chaîne de répondeurs — `NSWindow`/`NSApplication` l'implémentent déjà,
//!   aucun code Rust supplémentaire n'est nécessaire pour que ça fonctionne.
//! - Actions **propres à l'application** (Ouvrir, Exporter une copie,
//!   basculer l'apparence) : nécessitent une cible réelle, donc une classe
//!   Objective-C définie ici (`MenuTarget`, via `objc2::define_class!`) dont
//!   les méthodes poussent une [`MenuCommand`] dans un canal MPSC lu à
//!   chaque frame par `ViewerApp::update` (voir `main.rs`).
//!
//! `⌘Z`/`⌘⇧Z` (Undo/Redo) et `⌘S` (Enregistrer) sont câblés depuis que
//! `pdf-edit::EditSession` existe réellement (Sprints 13-17) — voir
//! `MenuCommand::Undo`/`Redo`/`Save`. `⌘S` fait maintenant un vrai
//! "Enregistrer" (écrit dans le fichier ouvert) ; "Exporter une copie…" est
//! resté, déplacé sur `⇧⌘S`.
//!
//! `⌘P` (Imprimer…, Sprint 21, #48) délègue à Aperçu via AppleScript
//! (`ViewerApp::print_document`, `main.rs`) plutôt qu'un pipeline
//! `NSPrintOperation` maison — cette app n'a pas de vraie `NSView` de
//! contenu à imprimer (tout passe par une texture `egui`/`wgpu`), et cette
//! approche donne gratuitement l'aperçu et la sélection de pages du système.
//!
//! `⌘T` (Nouvel onglet) et `⌘W` (Fermer l'onglet, Sprint 49) : onglets
//! multi-documents dans une seule fenêtre (`ViewerApp` porte `Vec<DocumentTab>`,
//! voir `main.rs`) — `⌘W` ferme l'onglet actif, pas la fenêtre entière,
//! contrairement à la sémantique standard AppKit de `performClose:`
//! (toujours disponible, mais déplacée sur `⇧⌘W`).
//!
//! **Non fait** (voir sprint.md) : Quick Look — nécessiterait une extension
//! d'application séparée (`.qlgenerator`/`appex`, bundle et cible de build
//! distincts d'Xcode), hors périmètre d'un simple binaire `cargo`.

use std::cell::{Cell, RefCell};
use std::ffi::CString;
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender};

use objc2::encode::Encode;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Imp, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
    NSApplicationTerminateReply, NSEventModifierFlags, NSMenu, NSMenuItem,
};
use objc2_foundation::{ns_string, NSObject, NSObjectProtocol, NSString};

/// Commande émise par un item de menu propre à l'application, à traiter au
/// prochain `update()` de `ViewerApp` (jamais directement depuis le
/// sélecteur Objective-C : on reste sur le thread principal mais on évite
/// de coupler l'état `egui` au callback AppKit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuCommand {
    OpenDocument,
    ExportCopyAs,
    ToggleDarkMode,
    Save,
    Undo,
    Redo,
    Print,
    /// "Fermer l'onglet" (Sprint 49, `⌘W`) — remplace `performClose:` comme
    /// action par défaut de `⌘W` puisque l'app gère désormais plusieurs
    /// documents en onglets dans une seule fenêtre : fermer *la fenêtre*
    /// n'a plus le même sens que fermer *l'onglet actif*. `performClose:`
    /// reste disponible sur `⇧⌘W` pour fermer réellement la fenêtre.
    CloseTab,
    /// "Quitter PapyrusPDF" (`⌘Q`, AUDIT_FIXES_2026-09-03.md #8) — routé vers
    /// une cible réelle plutôt que le `terminate:` standard de `NSApplication`
    /// (cible `nil`), pour que `ViewerApp::update` puisse d'abord vérifier
    /// s'il reste des éditions non enregistrées et proposer la même invite
    /// de confirmation que pour fermer un onglet.
    Quit,
}

/// Pousse une commande et réveille la boucle `egui` (audit 2026-10-26 #30) :
/// sans `request_repaint`, une commande émise alors que l'app est en
/// arrière-plan (Quitter depuis le Dock, déconnexion) n'était traitée qu'à
/// la prochaine frame, qui pouvait ne jamais venir tant que rien d'autre ne
/// déclenchait un rafraîchissement.
#[derive(Clone)]
struct CommandSink {
    sender: Sender<MenuCommand>,
    wake: Rc<dyn Fn()>,
}

impl CommandSink {
    fn send(&self, cmd: MenuCommand) {
        let _ = self.sender.send(cmd);
        (self.wake)();
    }
}

struct MenuTargetIvars {
    sink: CommandSink,
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = MenuTargetIvars]
    struct MenuTarget;

    unsafe impl NSObjectProtocol for MenuTarget {}

    impl MenuTarget {
        #[unsafe(method(openDocument:))]
        fn open_document(&self, _sender: Option<&AnyObject>) {
            self.ivars().sink.send(MenuCommand::OpenDocument);
        }

        #[unsafe(method(exportCopyAs:))]
        fn export_copy_as(&self, _sender: Option<&AnyObject>) {
            self.ivars().sink.send(MenuCommand::ExportCopyAs);
        }

        #[unsafe(method(toggleDarkMode:))]
        fn toggle_dark_mode(&self, _sender: Option<&AnyObject>) {
            self.ivars().sink.send(MenuCommand::ToggleDarkMode);
        }

        #[unsafe(method(saveDocument:))]
        fn save_document(&self, _sender: Option<&AnyObject>) {
            self.ivars().sink.send(MenuCommand::Save);
        }

        #[unsafe(method(undoEdit:))]
        fn undo_edit(&self, _sender: Option<&AnyObject>) {
            self.ivars().sink.send(MenuCommand::Undo);
        }

        #[unsafe(method(redoEdit:))]
        fn redo_edit(&self, _sender: Option<&AnyObject>) {
            self.ivars().sink.send(MenuCommand::Redo);
        }

        #[unsafe(method(printDocument:))]
        fn print_document(&self, _sender: Option<&AnyObject>) {
            self.ivars().sink.send(MenuCommand::Print);
        }

        #[unsafe(method(closeTab:))]
        fn close_tab(&self, _sender: Option<&AnyObject>) {
            self.ivars().sink.send(MenuCommand::CloseTab);
        }

        #[unsafe(method(quitApp:))]
        fn quit_app(&self, _sender: Option<&AnyObject>) {
            self.ivars().sink.send(MenuCommand::Quit);
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker, sink: CommandSink) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(MenuTargetIvars { sink });
        unsafe { msg_send![super(this), init] }
    }
}

/// Poignée conservée par `ViewerApp` : garde `MenuTarget` en vie (sinon
/// AppKit se retrouverait avec une cible de menu désallouée) et expose le
/// bout récepteur du canal de commandes.
pub struct NativeMenu {
    // Jamais lu directement : sa seule raison d'être est de garder `target`
    // vivant tant que `NativeMenu` existe (les `NSMenuItem` ne font que
    // référencer `target` sans en être propriétaires).
    _target: Retained<MenuTarget>,
    commands: Receiver<MenuCommand>,
}

impl NativeMenu {
    /// Construit et installe la barre de menus native, en remplacement de
    /// celle (minimale) que `winit` installe par défaut sur macOS.
    ///
    /// `dark` : apparence initiale, alignée sur le thème `egui` appliqué au
    /// démarrage (audit 2026-10-26 #41). `wake` est appelé après chaque
    /// commande poussée (typiquement `egui::Context::request_repaint`).
    ///
    /// Installe aussi le crochet `applicationShouldTerminate:` (audit
    /// 2026-10-26 #30, voir `install_terminate_hook`).
    pub fn install(mtm: MainThreadMarker, dark: bool, wake: impl Fn() + 'static) -> Self {
        let (sender, commands) = channel();
        let sink = CommandSink {
            sender,
            wake: Rc::new(wake),
        };
        let target = MenuTarget::new(mtm, sink.clone());
        let target_obj: &AnyObject = &target;

        set_dark_mode(mtm, dark);
        TERMINATE_SINK.with(|cell| *cell.borrow_mut() = Some(sink));
        if !install_terminate_hook(mtm) {
            eprintln!(
                "pdf-ui: could not install applicationShouldTerminate:, \
                 quitting from the Dock or at logout will not ask about unsaved changes"
            );
        }

        let app = NSApplication::sharedApplication(mtm);
        let main_menu = NSMenu::new(mtm);

        main_menu.addItem(&app_menu_item(mtm, target_obj));
        main_menu.addItem(&file_menu_item(mtm, target_obj));
        main_menu.addItem(&edit_menu_item(mtm, target_obj));
        main_menu.addItem(&view_menu_item(mtm, target_obj));
        main_menu.addItem(&window_menu_item(mtm));

        app.setMainMenu(Some(&main_menu));

        // Requis pour un binaire lancé "nu" (`cargo run`, pas un vrai `.app`
        // bundle avec un `Info.plist`) : sans ça, l'app peut rester en
        // arrière-plan côté AppKit même si sa fenêtre est visible, et sa
        // barre de menus ne devient jamais celle affichée par le système.
        // Voir l'exemple officiel `objc2`/`objc2-app-kit`
        // (`hello_world_app.rs`), qui documente exactement ce cas.
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        Self {
            _target: target,
            commands,
        }
    }

    /// À appeler une fois par frame : retourne toutes les commandes émises
    /// depuis le dernier appel (généralement 0 ou 1, un utilisateur ne
    /// spamme pas les items de menu à la fréquence d'affichage).
    pub fn drain_commands(&self) -> Vec<MenuCommand> {
        self.commands.try_iter().collect()
    }
}

fn item_with_action(
    mtm: MainThreadMarker,
    title: &str,
    action: objc2::runtime::Sel,
    key_equivalent: &str,
    target: Option<&AnyObject>,
) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            Some(action),
            &NSString::from_str(key_equivalent),
        )
    };
    unsafe { item.setTarget(target) };
    item
}

fn app_menu_item(mtm: MainThreadMarker, target: &AnyObject) -> Retained<NSMenuItem> {
    let submenu = NSMenu::new(mtm);
    // Cible réelle plutôt que `terminate:`/`nil` (voir la doc de
    // `MenuCommand::Quit`) : `ViewerApp::update` doit pouvoir vérifier les
    // éditions non enregistrées avant de laisser le processus se terminer.
    submenu.addItem(&item_with_action(
        mtm,
        "Quitter PapyrusPDF",
        sel!(quitApp:),
        "q",
        Some(target),
    ));
    let item = NSMenuItem::new(mtm);
    item.setSubmenu(Some(&submenu));
    item
}

fn file_menu_item(mtm: MainThreadMarker, target: &AnyObject) -> Retained<NSMenuItem> {
    let submenu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Fichier"));
    submenu.addItem(&item_with_action(
        mtm,
        "Ouvrir…",
        sel!(openDocument:),
        "o",
        Some(target),
    ));
    // "Nouvel onglet" (Sprint 49) : même action qu'"Ouvrir…" — les deux
    // ouvrent un fichier dans un nouvel onglet, seul le raccourci diffère
    // (convention macOS `⌘T` pour un nouvel onglet).
    submenu.addItem(&item_with_action(
        mtm,
        "Nouvel onglet",
        sel!(openDocument:),
        "t",
        Some(target),
    ));
    submenu.addItem(&NSMenuItem::separatorItem(mtm));
    submenu.addItem(&item_with_action(
        mtm,
        "Enregistrer",
        sel!(saveDocument:),
        "s",
        Some(target),
    ));
    let export_copy = item_with_action(
        mtm,
        "Exporter une copie…",
        sel!(exportCopyAs:),
        "s",
        Some(target),
    );
    export_copy
        .setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Shift);
    submenu.addItem(&export_copy);
    submenu.addItem(&NSMenuItem::separatorItem(mtm));
    submenu.addItem(&item_with_action(
        mtm,
        "Imprimer…",
        sel!(printDocument:),
        "p",
        Some(target),
    ));
    submenu.addItem(&NSMenuItem::separatorItem(mtm));
    submenu.addItem(&item_with_action(
        mtm,
        "Fermer l'onglet",
        sel!(closeTab:),
        "w",
        Some(target),
    ));
    // `performClose:` (ferme réellement la fenêtre) : implémenté par
    // `NSWindow` lui-même, cible `None` — déplacé sur `⇧⌘W` puisque `⌘W`
    // ferme maintenant l'onglet actif (voir `MenuCommand::CloseTab`).
    let close_window = item_with_action(mtm, "Fermer la fenêtre", sel!(performClose:), "w", None);
    close_window
        .setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Shift);
    submenu.addItem(&close_window);
    let item = NSMenuItem::new(mtm);
    item.setTitle(ns_string!("Fichier"));
    item.setSubmenu(Some(&submenu));
    item
}

fn edit_menu_item(mtm: MainThreadMarker, target: &AnyObject) -> Retained<NSMenuItem> {
    let submenu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Édition"));
    submenu.addItem(&item_with_action(
        mtm,
        "Annuler",
        sel!(undoEdit:),
        "z",
        Some(target),
    ));
    let redo = item_with_action(mtm, "Rétablir", sel!(redoEdit:), "z", Some(target));
    redo.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Shift);
    submenu.addItem(&redo);
    let item = NSMenuItem::new(mtm);
    item.setTitle(ns_string!("Édition"));
    item.setSubmenu(Some(&submenu));
    item
}

fn view_menu_item(mtm: MainThreadMarker, target: &AnyObject) -> Retained<NSMenuItem> {
    let submenu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Affichage"));
    submenu.addItem(&item_with_action(
        mtm,
        "Basculer le mode sombre",
        sel!(toggleDarkMode:),
        "",
        Some(target),
    ));
    submenu.addItem(&NSMenuItem::separatorItem(mtm));
    // `toggleFullScreen:` : implémenté par `NSWindow`, cible `None`.
    // Raccourci standard macOS : Ctrl+Cmd+F (Shift n'est pas nécessaire ici,
    // donc pas besoin d'exposer les modificateurs sur les autres items).
    let fullscreen = item_with_action(
        mtm,
        "Entrer en plein écran",
        sel!(toggleFullScreen:),
        "f",
        None,
    );
    fullscreen.setKeyEquivalentModifierMask(
        NSEventModifierFlags::Control | NSEventModifierFlags::Command,
    );
    submenu.addItem(&fullscreen);
    let item = NSMenuItem::new(mtm);
    item.setTitle(ns_string!("Affichage"));
    item.setSubmenu(Some(&submenu));
    item
}

fn window_menu_item(mtm: MainThreadMarker) -> Retained<NSMenuItem> {
    let submenu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("Fenêtre"));
    // `performMiniaturize:`/`performZoom:` : implémentés par `NSWindow`,
    // cible `None`.
    submenu.addItem(&item_with_action(
        mtm,
        "Réduire",
        sel!(performMiniaturize:),
        "m",
        None,
    ));
    submenu.addItem(&item_with_action(
        mtm,
        "Zoomer",
        sel!(performZoom:),
        "",
        None,
    ));
    let item = NSMenuItem::new(mtm);
    item.setTitle(ns_string!("Fenêtre"));
    item.setSubmenu(Some(&submenu));
    item
}

/// Force l'apparence de l'app (clair/sombre) via `NSApplication.appearance`
/// plutôt que de suivre l'apparence système — un vrai bouton "mode sombre",
/// pas juste une lecture passive du thème système. L'état lui-même vit dans
/// `ViewerApp::dark_mode` (audit 2026-10-26 #41 : une seule source de vérité,
/// l'ancien `thread_local` partait de `false` alors que le thème `egui` était
/// appliqué en sombre au démarrage, d'où un premier clic sans effet).
pub fn set_dark_mode(mtm: MainThreadMarker, dark: bool) {
    let app = NSApplication::sharedApplication(mtm);
    let name = if dark {
        unsafe { NSAppearanceNameDarkAqua }
    } else {
        unsafe { NSAppearanceNameAqua }
    };
    let appearance = NSAppearance::appearanceNamed(name);
    app.setAppearance(appearance.as_deref());
}

thread_local! {
    /// Destination des demandes de terminaison venues d'AppKit (Dock,
    /// déconnexion, `osascript … quit`), voir `application_should_terminate`.
    static TERMINATE_SINK: RefCell<Option<CommandSink>> = const { RefCell::new(None) };
    /// Recopié à chaque frame par `ViewerApp::update` (voir
    /// `set_has_unsaved_changes`) : `applicationShouldTerminate:` est appelé
    /// par AppKit hors de toute frame `egui` et doit répondre tout de suite.
    static HAS_UNSAVED_CHANGES: Cell<bool> = const { Cell::new(false) };
}

/// À appeler à chaque frame : indique s'il reste au moins un onglet avec des
/// éditions non enregistrées (audit 2026-10-26 #30).
pub fn set_has_unsaved_changes(dirty: bool) {
    HAS_UNSAVED_CHANGES.with(|cell| cell.set(dirty));
}

/// Réponse à `applicationShouldTerminate:` : laisse AppKit terminer tout de
/// suite s'il n'y a rien à perdre (une déconnexion ou un arrêt du système ne
/// doivent pas être bloqués sans raison), sinon annule et laisse
/// `ViewerApp` dérouler l'invite « non enregistré » de `⌘Q`.
fn terminate_reply(has_unsaved_changes: bool) -> NSApplicationTerminateReply {
    if has_unsaved_changes {
        NSApplicationTerminateReply::TerminateCancel
    } else {
        NSApplicationTerminateReply::TerminateNow
    }
}

/// Implémentation de `-[delegate applicationShouldTerminate:]`, greffée à
/// l'exécution sur la classe du délégué de `winit` (voir
/// `install_terminate_hook`). Ne doit jamais paniquer : elle est appelée
/// depuis du code Objective-C.
unsafe extern "C-unwind" fn application_should_terminate(
    _this: *mut AnyObject,
    _cmd: Sel,
    _sender: *mut AnyObject,
) -> NSApplicationTerminateReply {
    let dirty = HAS_UNSAVED_CHANGES.try_with(Cell::get).unwrap_or(false);
    let reply = terminate_reply(dirty);
    if reply == NSApplicationTerminateReply::TerminateCancel {
        let _ = TERMINATE_SINK.try_with(|cell| {
            if let Ok(sink) = cell.try_borrow() {
                if let Some(sink) = sink.as_ref() {
                    sink.send(MenuCommand::Quit);
                }
            }
        });
    }
    reply
}

/// Audit 2026-10-26 #30 : Quitter depuis le Dock, une déconnexion ou un
/// `osascript -e 'quit app …'` passent par `-[NSApplication terminate:]`,
/// qui consulte `applicationShouldTerminate:` du délégué de l'application
/// — jamais par l'item de menu `quitApp:`. Le délégué appartient à `winit`,
/// qui vérifie lui-même sa classe (`ApplicationDelegate::get` panique si on
/// le remplace) : on ne peut donc pas installer notre propre délégué. On
/// ajoute plutôt la méthode à **sa** classe à l'exécution
/// (`class_addMethod`, qui refuse d'écraser une méthode existante ; `winit`
/// 0.30 n'implémente pas celle-ci), puis on réaffecte le même délégué pour
/// qu'AppKit réévalue les méthodes auxquelles il répond. Renvoie `false` si
/// le crochet n'a pas pu être posé.
fn install_terminate_hook(mtm: MainThreadMarker) -> bool {
    let app = NSApplication::sharedApplication(mtm);
    let Some(delegate) = app.delegate() else {
        return false;
    };
    let delegate_obj: &AnyObject = delegate.as_ref();
    let class = delegate_obj.class();
    let selector = sel!(applicationShouldTerminate:);
    if class.instance_method(selector).is_some() {
        // Déjà présente (une autre version de `winit`, ou déjà posée) : on
        // n'écrase pas une implémentation qu'on ne connaît pas.
        return false;
    }
    let Ok(types) = CString::new(format!(
        "{}{}{}{}",
        NSApplicationTerminateReply::ENCODING,
        <*mut AnyObject>::ENCODING,
        Sel::ENCODING,
        <*mut AnyObject>::ENCODING,
    )) else {
        return false;
    };
    type ShouldTerminateFn = unsafe extern "C-unwind" fn(
        *mut AnyObject,
        Sel,
        *mut AnyObject,
    ) -> NSApplicationTerminateReply;
    // SAFETY : `Imp` est le type opaque d'un pointeur de méthode ; la
    // signature réelle (self, _cmd, sender) -> NSUInteger correspond à
    // l'encodage `types` passé à `class_addMethod`.
    let imp: Imp =
        unsafe { std::mem::transmute::<ShouldTerminateFn, Imp>(application_should_terminate) };
    // SAFETY : `class` est une classe déjà enregistrée ; le runtime
    // Objective-C est thread-safe pour `class_addMethod`, et on est de toute
    // façon sur le thread principal.
    let added = unsafe {
        objc2::ffi::class_addMethod(
            class as *const objc2::runtime::AnyClass as *mut objc2::runtime::AnyClass,
            selector,
            imp,
            types.as_ptr(),
        )
    };
    if !added.as_bool() {
        return false;
    }
    app.setDelegate(Some(&delegate));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminate_is_cancelled_only_when_there_are_unsaved_changes() {
        assert_eq!(
            terminate_reply(true),
            NSApplicationTerminateReply::TerminateCancel
        );
        assert_eq!(
            terminate_reply(false),
            NSApplicationTerminateReply::TerminateNow
        );
    }

    /// Sans fenêtre : appelle directement l'implémentation greffée sur le
    /// délégué, comme le ferait AppKit, et vérifie qu'elle pousse `Quit`
    /// (et réveille `egui`) seulement s'il y a des éditions à protéger.
    #[test]
    fn should_terminate_pushes_quit_and_wakes_only_when_dirty() {
        let (sender, commands) = channel();
        let woken = Rc::new(Cell::new(0));
        let woken_in_sink = woken.clone();
        TERMINATE_SINK.with(|cell| {
            *cell.borrow_mut() = Some(CommandSink {
                sender,
                wake: Rc::new(move || woken_in_sink.set(woken_in_sink.get() + 1)),
            })
        });
        let call = || unsafe {
            application_should_terminate(
                std::ptr::null_mut(),
                sel!(applicationShouldTerminate:),
                std::ptr::null_mut(),
            )
        };

        set_has_unsaved_changes(false);
        assert_eq!(call(), NSApplicationTerminateReply::TerminateNow);
        assert!(commands.try_recv().is_err());
        assert_eq!(woken.get(), 0);

        set_has_unsaved_changes(true);
        assert_eq!(call(), NSApplicationTerminateReply::TerminateCancel);
        assert_eq!(commands.try_recv(), Ok(MenuCommand::Quit));
        assert_eq!(woken.get(), 1);

        TERMINATE_SINK.with(|cell| *cell.borrow_mut() = None);
        set_has_unsaved_changes(false);
    }
}
