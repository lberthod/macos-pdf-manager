//! Journal d'opérations d'édition (undo/redo, sauvegarde incrémentale) —
//! Sprint 13-14 (voir sprint.md). Construit sur trois briques de
//! `pdf-core` ajoutées pour ce sprint : `writer` (sérialisation d'`Object`),
//! `Document::save_incremental` (ajout en fin de fichier + xref chaînée),
//! et `Interpreter::run_page_with_annotations` (rendu des `/AP /N`).
//!
//! `EditSession` porte un `Document` en lecture seule plus un ensemble
//! d'objets *en attente* (`pending`) — nouveaux ou mise à jour d'objets
//! existants — jamais écrits sur disque tant que `save_as` n'est pas
//! appelé. Chaque opération sémantique (ajouter une annotation, remplir un
//! champ de formulaire) empile un [`EditOp`] qui capture l'état "avant" de
//! chaque objet existant qu'elle modifie, pour permettre un `undo` exact ;
//! les nouveaux objets qu'elle crée (annotation, flux d'apparence, police)
//! restent dans `pending` même après un `undo` — un `undo` d'ajout
//! d'annotation la rend orpheline (plus référencée depuis `/Annots`, donc
//! invisible et jamais visitée), il ne la supprime pas physiquement.
//! Nettoyer les objets orphelins est un problème distinct (garbage
//! collection, Sprint 15-16 dans sprint.md), pas traité ici.
//!
//! **Non fait dans cette passe** (voir sprint.md Sprint 13-14) :
//! - Pas d'interface `pdf-ui` pour dessiner une annotation ou cliquer un
//!   champ de formulaire — seule l'API `pdf-edit` existe, testée
//!   directement et via `pdf-cli`. Le câblage UI (outil de surlignage à la
//!   souris, édition de champ au clic) est un chantier UX séparé.
//! - Transparence partielle seulement sur les surlignages : `pdf-core::interp`
//!   gère `/ca`/`/CA` (`ExtGState`) en plus de `/LW`, donc `add_highlight_annotation`
//!   rend son aplat à `HIGHLIGHT_FILL_ALPHA` d'opacité constante plutôt qu'en
//!   couleur pleine — mais pas de vrais groupes de transparence ni de modes de
//!   fusion (`Multiply`, utilisé par les vrais lecteurs pour les surlignages),
//!   donc le rendu reste une approximation.
//! - Un seul niveau de nom de champ (`/T` direct) est résolu pour
//!   `set_form_field_value` — pas de noms qualifiés par `/Parent`
//!   (`"parent.enfant"`), rare en dehors de formulaires très structurés.
//! - Signatures numériques, cases à cocher/boutons radio, formes/lignes
//!   libres : non faits (voir sprint.md, portée progressive prévue au-delà
//!   de ce sprint).

use pdf_core::document::Document;
use pdf_core::object::{Dictionary, ObjRef, Object, Stream};
use std::collections::HashMap;
use std::path::Path;

mod redact;

/// Une opération d'édition réversible : capture, pour chaque objet
/// **existant** modifié, sa valeur avant (`undo`) et après (`redo`)
/// l'opération. Les objets nouvellement créés par l'opération ne sont pas
/// listés ici (voir la doc de module).
///
/// Chaque objet est désigné par sa référence complète, génération comprise
/// (audit 2026-10-26 #39) : un objet dont l'entrée xref porte une génération
/// non nulle doit être réécrit `N G obj`, sinon les références `N G R` qui
/// le désignent ne le retrouvent plus chez un lecteur strict. Un même objet
/// peut apparaître plusieurs fois (une opération de page qui aplatit l'arbre
/// puis retouche le catalogue) : `commit`/`redo` appliquent les entrées dans
/// l'ordre, `undo` en ordre inverse.
#[derive(Debug, Clone)]
struct EditOp {
    modified: Vec<(ObjRef, Object, Object)>,
    /// Objets de `modified` absents de `pending` avant cette opération : les
    /// annuler par `rollback_to` les retire de `pending` plutôt que d'y
    /// réécrire leur valeur d'origine (voir `EditMark`).
    first_touched: Vec<u32>,
    /// Pile `redo` vidée par le `commit` de cette opération, rendue par
    /// `rollback_to`.
    cleared_redo: Vec<EditOp>,
}

impl EditOp {
    fn new(modified: Vec<(ObjRef, Object, Object)>) -> Self {
        Self {
            modified,
            first_touched: Vec::new(),
            cleared_redo: Vec::new(),
        }
    }
}

/// Point de reprise pris avant une édition (`EditSession::mark`), auquel
/// `EditSession::rollback_to` ramène la session si l'édition échoue ou si
/// son résultat ne peut pas être sérialisé (audit 2026-10-26 #40).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditMark {
    undo_len: usize,
    next_num: u32,
}

/// État de l'arbre de pages une fois "aplati" (Sprint 15-16) — voir
/// `EditSession::ensure_flat_page_tree`. `order` est la source de vérité
/// pour l'ordre des pages une fois ce mode déclenché : les opérations de
/// manipulation de pages (insertion/suppression/déplacement) le lisent et
/// l'écrivent directement, sans reparcourir `Document::pages()`.
struct PageTreeState {
    pages_node_ref: ObjRef,
    order: Vec<ObjRef>,
}

/// Champ de formulaire texte visible, tel que renvoyé par
/// `EditSession::form_fields` — assez d'information pour dessiner un
/// contour cliquable et pré-remplir une modale de saisie avec la valeur
/// actuelle.
#[derive(Debug, Clone, PartialEq)]
pub struct FormFieldInfo {
    pub obj_ref: ObjRef,
    pub name: String,
    pub rect: [f64; 4],
    pub value: String,
}

/// Case à cocher visible, telle que renvoyée par `EditSession::checkbox_fields`
/// (#43 suite) — pas les boutons radio groupés ni les boutons-poussoir, voir
/// la doc de `checkbox_fields`.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckboxFieldInfo {
    pub obj_ref: ObjRef,
    pub name: String,
    pub rect: [f64; 4],
    pub checked: bool,
    /// Nom de l'état "coché" dans `/AP /N` (ex. `"Yes"`, `"1"` — variable
    /// d'un générateur PDF à l'autre), utile pour l'affichage/le débogage
    /// mais pas nécessaire pour basculer l'état (`set_checkbox_field_value`
    /// le retrouve lui-même).
    pub on_state: String,
}

/// Une option (un widget-enfant) d'un groupe de boutons radio, telle que
/// renvoyée par `EditSession::radio_groups` — voir sa doc.
#[derive(Debug, Clone, PartialEq)]
pub struct RadioOptionInfo {
    pub obj_ref: ObjRef,
    pub rect: [f64; 4],
    pub on_state: String,
    pub selected: bool,
}

/// Groupe de boutons radio visible, tel que renvoyé par
/// `EditSession::radio_groups` (#43 suite) — un champ `/AcroForm` avec
/// plusieurs `/Kids`, une option par widget.
#[derive(Debug, Clone, PartialEq)]
pub struct RadioGroupInfo {
    pub field_ref: ObjRef,
    pub name: String,
    pub options: Vec<RadioOptionInfo>,
}

/// Champ liste/menu déroulant (`/FT /Ch`, pas `MultiSelect`) visible, tel
/// que renvoyé par `EditSession::choice_fields` (#43 suite, dernier
/// sous-cas) — voir sa doc pour la sémantique de `options`/`selected_index`.
#[derive(Debug, Clone, PartialEq)]
pub struct ChoiceFieldInfo {
    pub obj_ref: ObjRef,
    pub name: String,
    pub rect: [f64; 4],
    pub options: Vec<String>,
    pub selected_index: Option<usize>,
}

pub struct EditSession {
    doc: Document,
    /// Objets nouveaux ou mis à jour, pas encore écrits sur disque —
    /// numéro d'objet -> valeur courante (génération dans `generations`).
    pending: std::collections::BTreeMap<u32, Object>,
    /// Génération des objets existants modifiés dont l'entrée xref n'est pas
    /// 0 (audit 2026-10-26 #39), relevée sur la référence par laquelle chaque
    /// opération les a atteints. Absent : génération 0.
    generations: HashMap<u32, u16>,
    next_num: u32,
    undo_stack: Vec<EditOp>,
    redo_stack: Vec<EditOp>,
    page_tree: Option<PageTreeState>,
    /// Dernier nœud `/Pages` aplati créé par `ensure_flat_page_tree`, gardé
    /// même quand `page_tree` est désactivé par un `undo` : un `redo` qui
    /// refait pointer `/Root` vers lui doit le réactiver (voir
    /// `sync_page_tree`).
    flat_pages_node: Option<ObjRef>,
    /// Longueur d'`undo_stack` au moment de la dernière sauvegarde réussie
    /// (`save_as`/`save_redacted`) — voir `is_dirty`. `0` à l'ouverture,
    /// avant toute sauvegarde.
    saved_undo_len: usize,
}

impl EditSession {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        Self::open_with_password(path, b"")
    }

    /// Comme `open`, avec un mot de passe utilisateur explicite (Sprint 58,
    /// `audit50quest.md` #50) — voir `pdf_core::Document::open_with_password`.
    /// Sans effet sur un document non chiffré.
    pub fn open_with_password(path: impl AsRef<Path>, password: &[u8]) -> Result<Self, String> {
        let data = std::fs::read(path.as_ref()).map_err(|e| e.to_string())?;
        Self::from_bytes(data, password)
    }

    /// Comme `open_with_password`, à partir d'octets déjà lus plutôt que
    /// d'un chemin — `data: impl Into<Arc<[u8]>>` accepte un `Arc<[u8]>`
    /// déjà construit par l'appelant (AUDIT_FIXES_2026-09-03.md O1) :
    /// `pdf_app::Session::open_with_password` lit le fichier une seule fois
    /// et partage cette même référence entre son propre `Document` et celui
    /// de cette session d'édition, plutôt que de relire le fichier une
    /// seconde fois et d'en garder une deuxième copie complète en mémoire.
    pub fn from_bytes(
        data: impl Into<std::sync::Arc<[u8]>>,
        password: &[u8],
    ) -> Result<Self, String> {
        let doc = Document::open_with_password(data, password).map_err(|e| e.to_string())?;
        let next_num = doc.next_free_object_num();
        Ok(Self {
            doc,
            pending: std::collections::BTreeMap::new(),
            generations: HashMap::new(),
            next_num,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            page_tree: None,
            flat_pages_node: None,
            saved_undo_len: 0,
        })
    }

    /// Vrai s'il y a des éditions non enregistrées depuis la dernière
    /// `save_as`/`save_redacted` réussie (AUDIT_FIXES_2026-09-03.md #8) : la
    /// longueur d'`undo_stack` a changé depuis — que ce soit par une
    /// nouvelle édition (elle grandit) ou par un `undo` d'une édition déjà
    /// sauvegardée (elle rétrécit, l'état sur disque ne correspond plus non
    /// plus). Ne détecte que les opérations qui passent par `commit` (voir sa
    /// doc) ; suffisant en pratique, toute opération visible à l'utilisateur
    /// en passe.
    pub fn is_dirty(&self) -> bool {
        self.undo_stack.len() != self.saved_undo_len
    }

    /// Accès en lecture au document sous-jacent — pour inspecter l'état
    /// courant (déjà modifié ou non) sans passer par `pdf-app`.
    pub fn document(&self) -> &Document {
        &self.doc
    }

    fn alloc_num(&mut self) -> u32 {
        let num = self.next_num;
        self.next_num += 1;
        num
    }

    /// Valeur courante d'un objet : dans `pending` s'il a déjà été touché
    /// par cette session, sinon résolu depuis le document original.
    fn current(&self, num: u32) -> Result<Object, String> {
        if let Some(obj) = self.pending.get(&num) {
            return Ok(obj.clone());
        }
        self.doc
            .resolve(ObjRef::new(num, 0))
            .map_err(|e| e.to_string())
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        let Some(op) = self.undo_stack.pop() else {
            return false;
        };
        for (r, before, _after) in op.modified.iter().rev() {
            self.pending.insert(r.num, before.clone());
        }
        self.redo_stack.push(op);
        self.sync_page_tree();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(op) = self.redo_stack.pop() else {
            return false;
        };
        for (r, _before, after) in &op.modified {
            self.pending.insert(r.num, after.clone());
        }
        self.undo_stack.push(op);
        self.sync_page_tree();
        true
    }

    /// Réaligne `page_tree` sur l'état que `undo`/`redo` vient de restaurer
    /// dans `pending` : `undo`/`redo` ne connaissent que des paires (numéro
    /// d'objet, valeur), pas la sémantique « arbre de pages aplati ».
    ///
    /// Audit 2026-10-26 #6 : seul l'ordre (`order`) était recalé. Après
    /// l'annulation de la *première* opération de page, `/Root /Pages`
    /// repointe vers l'arbre d'origine, mais `page_tree` restait actif et les
    /// opérations suivantes modifiaient un nœud `/Pages` devenu orphelin.
    /// `delete_page(0)`, `undo()`, `delete_page(1)` annonçait ainsi 4 pages
    /// pour un fichier sauvegardé qui en gardait 5. L'aplatissement est
    /// désormais actif si et seulement si `/Root` pointe vers le nœud aplati.
    fn sync_page_tree(&mut self) {
        let Some(node) = self.flat_pages_node else {
            return;
        };
        if self.root_pages_ref() != Some(node) {
            self.page_tree = None;
            return;
        }
        let order = self
            .current(node.num)
            .ok()
            .and_then(|obj| {
                obj.as_dict()
                    .and_then(|d| d.get("Kids"))
                    .and_then(|o| o.as_array())
                    .map(|kids| kids.iter().filter_map(|o| o.as_reference()).collect())
            })
            .unwrap_or_default();
        self.page_tree = Some(PageTreeState {
            pages_node_ref: node,
            order,
        });
    }

    /// `/Pages` du catalogue courant (`/Root` lu dans `pending` d'abord).
    fn root_pages_ref(&self) -> Option<ObjRef> {
        let root_ref = self.doc.trailer().get("Root")?.as_reference()?;
        self.current(root_ref.num)
            .ok()?
            .as_dict()?
            .get("Pages")?
            .as_reference()
    }

    /// Référence de la page `index` dans l'ordre **courant**. Audit
    /// 2026-10-26 #4 : les opérations d'annotation et de caviardage
    /// résolvaient l'index sur l'arbre de pages *d'origine*
    /// (`self.doc.page(index)`), alors que `pdf-app` renumérote les pages
    /// après chaque insertion, suppression ou déplacement. Après
    /// `delete_page(0)`, surligner la page affichée en position 0 accrochait
    /// l'annotation à la page supprimée. Une fois l'arbre aplati, c'est
    /// `page_tree.order` qui fait foi ; avant, l'arbre d'origine n'a pas
    /// changé d'ordre.
    fn page_ref_at(&self, index: usize) -> Result<ObjRef, String> {
        if let Some(state) = &self.page_tree {
            return state.order.get(index).copied().ok_or_else(|| {
                format!(
                    "page index {index} out of bounds (0..{})",
                    state.order.len()
                )
            });
        }
        let page = self.doc.page(index).map_err(|e| e.to_string())?;
        page.object_ref
            .ok_or_else(|| "page has no indirect object reference".to_string())
    }

    /// Résout `obj` dans l'état courant : une référence est suivie via
    /// `current` (objets en attente d'abord), toute autre valeur est clonée.
    fn resolve_current(&self, obj: &Object) -> Result<Object, String> {
        match obj {
            Object::Reference(r) => self.current(r.num),
            other => Ok(other.clone()),
        }
    }

    /// Ressources courantes de la page `index`, dont le dictionnaire courant
    /// est `page_dict` : ses propres `/Resources` résolues dans l'état
    /// courant si elle en a ; sinon celles héritées de l'arbre d'origine, qui
    /// ne change pas tant qu'il n'est pas aplati (une fois aplati, chaque
    /// page porte les siennes).
    fn page_resources(&self, index: usize, page_dict: &Dictionary) -> Result<Dictionary, String> {
        match page_dict.get("Resources") {
            Some(res) => Ok(self
                .resolve_current(res)?
                .as_dict()
                .cloned()
                .unwrap_or_else(Dictionary::new)),
            None if self.page_tree.is_some() => Ok(Dictionary::new()),
            None => Ok(self.doc.page(index).map_err(|e| e.to_string())?.resources),
        }
    }

    /// `/Contents` de `page_dict` décodé dans l'état courant (flux en
    /// attente d'abord), plusieurs flux étant joints par un saut de ligne
    /// comme dans `Document::page_content` (ISO 32000-1 §7.8.2).
    fn current_page_content(&self, page_dict: &Dictionary) -> Result<Vec<u8>, String> {
        let Some(contents) = page_dict.get("Contents") else {
            return Ok(Vec::new());
        };
        let streams = match self.resolve_current(contents)? {
            Object::Array(items) => items
                .iter()
                .map(|o| self.resolve_current(o))
                .collect::<Result<Vec<_>, _>>()?,
            other => vec![other],
        };
        let mut out = Vec::new();
        for obj in streams {
            let Object::Stream(stream) = obj else {
                continue;
            };
            out.extend_from_slice(
                &pdf_core::filters::decode_stream(&stream).map_err(|e| e.to_string())?,
            );
            out.push(b'\n');
        }
        Ok(out)
    }

    /// Copie de `resources` dont `/XObject` ne garde que les noms de `used`,
    /// ou `None` si aucun XObject n'est à retirer (les ressources restent
    /// alors inchangées, y compris leur éventuel héritage).
    fn resources_without_unused_xobjects(
        &self,
        resources: &Dictionary,
        used: &std::collections::HashSet<String>,
    ) -> Result<Option<Dictionary>, String> {
        let Some(xobjects) = resources.get("XObject") else {
            return Ok(None);
        };
        let Some(xobjects) = self.resolve_current(xobjects)?.as_dict().cloned() else {
            return Ok(None);
        };
        let mut kept = Dictionary::new();
        let mut removed_any = false;
        for (name, value) in xobjects.iter() {
            if used.contains(name.as_str()) {
                kept.insert(name.clone(), value.clone());
            } else {
                removed_any = true;
            }
        }
        if !removed_any {
            return Ok(None);
        }
        let mut filtered = resources.clone();
        filtered.insert("XObject", Object::Dictionary(kept));
        Ok(Some(filtered))
    }

    fn commit(&mut self, mut op: EditOp) {
        op.first_touched.clear();
        for (r, _before, after) in &op.modified {
            if r.gen != 0 {
                self.generations.insert(r.num, r.gen);
            }
            if self.pending.insert(r.num, after.clone()).is_none() {
                op.first_touched.push(r.num);
            }
        }
        op.cleared_redo = std::mem::take(&mut self.redo_stack);
        self.undo_stack.push(op);
    }

    /// Valeur de l'objet `num` en tenant compte des modifications `staged`
    /// d'une opération en cours de construction, pas encore passées par
    /// `commit` : la dernière valeur « après » qui le concerne, sinon sa
    /// valeur courante. Indispensable quand une opération retouche deux fois
    /// le même objet (le catalogue, modifié par `ensure_flat_page_tree` puis
    /// par la mise à jour de `/AcroForm`) : relire `current` perdrait la
    /// première modification.
    fn staged(&self, num: u32, staged: &[(ObjRef, Object, Object)]) -> Result<Object, String> {
        match staged.iter().rev().find(|(r, _, _)| r.num == num) {
            Some((_, _, after)) => Ok(after.clone()),
            None => self.current(num),
        }
    }

    /// Ajoute à `staged` le remplacement de l'objet `r` par `after`, sa valeur
    /// « avant » étant lue par `staged`.
    fn stage(
        &self,
        staged: &mut Vec<(ObjRef, Object, Object)>,
        r: ObjRef,
        after: Object,
    ) -> Result<(), String> {
        let before = self.staged(r.num, staged)?;
        staged.push((r, before, after));
        Ok(())
    }

    /// Point de reprise pour `rollback_to` (audit 2026-10-26 #40), à prendre
    /// juste avant une édition.
    pub fn mark(&self) -> EditMark {
        EditMark {
            undo_len: self.undo_stack.len(),
            next_num: self.next_num,
        }
    }

    /// Ramène la session à l'état de `mark`, comme si les éditions faites
    /// depuis n'avaient jamais eu lieu : leurs opérations quittent la pile
    /// `undo` sans entrer dans la pile `redo` (qui retrouve son contenu
    /// d'avant), et les objets qu'elles ont créés ou touchés pour la première
    /// fois quittent `pending`. Sert quand une édition réussie produit un
    /// document que `to_bytes` ne sait pas écrire (fichier ouvert par
    /// reconstruction de sa xref, par exemple) : l'opération restait sinon
    /// dans la pile, la session se disait modifiée et toute sauvegarde
    /// échouait. Sert aussi après une édition qui échoue à mi-chemin et a
    /// déjà alloué des objets.
    ///
    /// Sans effet si `mark` ne précède pas l'état courant (une opération a
    /// été annulée par `undo` depuis).
    pub fn rollback_to(&mut self, mark: EditMark) {
        if self.undo_stack.len() < mark.undo_len || self.next_num < mark.next_num {
            return;
        }
        while self.undo_stack.len() > mark.undo_len {
            let Some(op) = self.undo_stack.pop() else {
                break;
            };
            for (r, before, _after) in op.modified.iter().rev() {
                self.pending.insert(r.num, before.clone());
            }
            for num in &op.first_touched {
                self.pending.remove(num);
            }
            self.redo_stack = op.cleared_redo;
        }
        // Objets créés depuis `mark` : plus référencés par aucun objet resté
        // dans `pending` une fois les modifications ci-dessus défaites.
        let _ = self.pending.split_off(&mark.next_num);
        self.next_num = mark.next_num;
        if self.flat_pages_node.is_some_and(|r| r.num >= mark.next_num) {
            self.flat_pages_node = None;
            self.page_tree = None;
        }
        self.sync_page_tree();
    }

    /// Référence et dictionnaire du catalogue dans l'état `staged`, et son
    /// `/AcroForm` s'il en a un : référence de l'objet qui le porte (`None`
    /// s'il est direct dans le catalogue) et dictionnaire.
    fn acroform_slot(
        &self,
        staged: &[(ObjRef, Object, Object)],
    ) -> Result<(ObjRef, Option<ObjRef>, Option<Dictionary>), String> {
        let root_ref = self
            .doc
            .trailer()
            .get("Root")
            .and_then(|o| o.as_reference())
            .ok_or_else(|| "trailer /Root is not an indirect reference".to_string())?;
        let root = self.staged(root_ref.num, staged)?;
        let root = root
            .as_dict()
            .ok_or_else(|| "/Root is not a dictionary".to_string())?;
        Ok(match root.get("AcroForm") {
            Some(Object::Reference(r)) => (
                root_ref,
                Some(*r),
                self.staged(r.num, staged)
                    .ok()
                    .and_then(|o| o.as_dict().cloned()),
            ),
            Some(Object::Dictionary(d)) => (root_ref, None, Some(d.clone())),
            _ => (root_ref, None, None),
        })
    }

    /// Enregistre dans `staged` le nouveau dictionnaire `/AcroForm`, là où
    /// `acroform_slot` l'a trouvé (objet séparé, ou catalogue s'il y est
    /// direct ou absent).
    fn stage_acroform(
        &self,
        staged: &mut Vec<(ObjRef, Object, Object)>,
        root_ref: ObjRef,
        acroform_ref: Option<ObjRef>,
        acroform: Dictionary,
    ) -> Result<(), String> {
        if let Some(r) = acroform_ref {
            return self.stage(staged, r, Object::Dictionary(acroform));
        }
        let mut root = self
            .staged(root_ref.num, staged)?
            .as_dict()
            .cloned()
            .ok_or_else(|| "/Root is not a dictionary".to_string())?;
        root.insert("AcroForm", Object::Dictionary(acroform));
        self.stage(staged, root_ref, Object::Dictionary(root))
    }

    /// Tableau `key` (`/Fields`, `/CO`) de `acroform` dans l'état `staged` :
    /// référence de l'objet tableau s'il est indirect, et ses éléments.
    fn acroform_list(
        &self,
        acroform: &Dictionary,
        key: &str,
        staged: &[(ObjRef, Object, Object)],
    ) -> (Option<ObjRef>, Vec<Object>) {
        match acroform.get(key) {
            Some(Object::Reference(r)) => (
                Some(*r),
                self.staged(r.num, staged)
                    .ok()
                    .and_then(|o| o.as_array().map(<[Object]>::to_vec))
                    .unwrap_or_default(),
            ),
            Some(Object::Array(items)) => (None, items.clone()),
            _ => (None, Vec::new()),
        }
    }

    /// Écrit `items` comme nouveau tableau `key` d'`acroform` : dans l'objet
    /// tableau `list_ref` s'il est indirect, sinon directement dans
    /// `acroform` (que l'appelant doit alors enregistrer).
    fn stage_acroform_list(
        &self,
        staged: &mut Vec<(ObjRef, Object, Object)>,
        acroform: &mut Dictionary,
        key: &str,
        list_ref: Option<ObjRef>,
        items: Vec<Object>,
    ) -> Result<(), String> {
        match list_ref {
            Some(r) => self.stage(staged, r, Object::Array(items)),
            None => {
                acroform.insert(key, Object::Array(items));
                Ok(())
            }
        }
    }

    /// Champs de premier niveau de `/AcroForm /Fields` dans l'état courant
    /// (catalogue et formulaire lus dans `pending` d'abord) : une page
    /// supprimée ou fusionnée met `/Fields` à jour (audit 2026-10-26 #25), ce
    /// que la lecture du document d'origine ne verrait pas avant une
    /// sauvegarde.
    ///
    /// Un `/Root` direct dans le trailer (invalide, mais lisible) est lu tel
    /// quel dans le document d'origine, comme avant.
    fn current_top_level_fields(&self) -> Result<Vec<Object>, String> {
        let acroform = match self.acroform_slot(&[]) {
            Ok((_, _, acroform)) => acroform,
            Err(_) => {
                let root = self.doc.root().map_err(|e| e.to_string())?;
                root.get("AcroForm")
                    .and_then(|o| self.resolve_current(o).ok())
                    .and_then(|o| o.as_dict().cloned())
            }
        };
        Ok(acroform
            .map(|acroform| self.acroform_list(&acroform, "Fields", &[]).1)
            .unwrap_or_default())
    }

    /// Retire de l'état `staged` les références que la suppression de la page
    /// `page_ref` laisse pendantes (audit 2026-10-26 #25) :
    ///
    /// - dans `/AcroForm /Fields` (et `/CO`), un champ dont tous les widgets
    ///   étaient sur cette page disparaît, et un champ qui en garde ailleurs
    ///   perd seulement ceux-là de ses `/Kids`. Un widget est sur la page s'il
    ///   figure dans ses `/Annots` ou si son `/P` la désigne. Un champ sans
    ///   aucun widget (champ calculé masqué) est conservé ;
    /// - dans `/Outlines`, un signet qui menait à cette page perd sa
    ///   destination (`/Dest`, ou `/A` d'une action `GoTo`) mais reste dans
    ///   l'arbre, comme le fait Acrobat. Les destinations nommées ne sont pas
    ///   suivies.
    ///
    /// Les champs et signets supprimés restaient référencés : un lecteur
    /// listait des champs dont le widget, avec sa valeur, n'était plus sur
    /// aucune page, et des signets vers une page absente.
    fn prune_references_to_page(
        &self,
        page_ref: ObjRef,
        staged: &mut Vec<(ObjRef, Object, Object)>,
    ) -> Result<(), String> {
        let page = self.staged(page_ref.num, staged)?;
        let mut removed_widgets = std::collections::HashSet::new();
        if let Some(annots) = page.as_dict().and_then(|d| d.get("Annots")) {
            if let Ok(Object::Array(items)) = self.resolve_staged(annots, staged) {
                removed_widgets
                    .extend(items.iter().filter_map(|o| o.as_reference()).map(|r| r.num));
            }
        }

        let (root_ref, acroform_ref, acroform) = self.acroform_slot(staged)?;
        if let Some(mut acroform) = acroform {
            let mut decisions = HashMap::new();
            let mut acroform_changed = false;
            for key in ["Fields", "CO"] {
                let (list_ref, items) = self.acroform_list(&acroform, key, staged);
                let mut kept = Vec::with_capacity(items.len());
                for item in &items {
                    let keep = match item.as_reference() {
                        Some(r) => self.prune_field(
                            r,
                            page_ref,
                            &removed_widgets,
                            staged,
                            &mut decisions,
                            0,
                        )?,
                        None => true,
                    };
                    if keep {
                        kept.push(item.clone());
                    }
                }
                if kept.len() != items.len() {
                    acroform_changed |= list_ref.is_none();
                    self.stage_acroform_list(staged, &mut acroform, key, list_ref, kept)?;
                }
            }
            if acroform_changed {
                self.stage_acroform(staged, root_ref, acroform_ref, acroform)?;
            }
        }

        let root = self.staged(root_ref.num, staged)?;
        let outlines = root
            .as_dict()
            .and_then(|d| d.get("Outlines"))
            .and_then(|o| self.resolve_staged(o, staged).ok());
        let mut stack: Vec<ObjRef> = outlines
            .as_ref()
            .and_then(|o| o.as_dict())
            .and_then(|d| d.get("First"))
            .and_then(|o| o.as_reference())
            .into_iter()
            .collect();
        let mut visited = std::collections::HashSet::new();
        while let Some(item_ref) = stack.pop() {
            if visited.len() >= MAX_OUTLINE_ITEMS || !visited.insert(item_ref.num) {
                continue;
            }
            let Some(mut item) = self
                .staged(item_ref.num, staged)
                .ok()
                .and_then(|o| o.as_dict().cloned())
            else {
                continue;
            };
            for key in ["Next", "First"] {
                if let Some(r) = item.get(key).and_then(|o| o.as_reference()) {
                    stack.push(r);
                }
            }
            let dest_is_gone = |dest: &Object| {
                self.resolve_staged(dest, staged)
                    .ok()
                    .and_then(|d| d.as_array().and_then(|a| a.first()).cloned())
                    .and_then(|first| first.as_reference())
                    .is_some_and(|r| r.num == page_ref.num)
            };
            let mut changed = false;
            if item.get("Dest").is_some_and(dest_is_gone) {
                item.remove("Dest");
                changed = true;
            }
            let goto_is_gone = item
                .get("A")
                .and_then(|a| self.resolve_staged(a, staged).ok())
                .and_then(|a| a.as_dict().cloned())
                .is_some_and(|a| {
                    a.get("S").and_then(|s| s.as_name()) == Some("GoTo")
                        && a.get("D").is_some_and(dest_is_gone)
                });
            if goto_is_gone {
                item.remove("A");
                changed = true;
            }
            if changed {
                self.stage(staged, item_ref, Object::Dictionary(item))?;
            }
        }
        Ok(())
    }

    /// Le champ `field` survit-il à la suppression de la page `page_ref` ?
    /// Voir `prune_references_to_page`. Enregistre dans `staged` la nouvelle
    /// liste `/Kids` d'un champ conservé qui perd des widgets. Mémoïsé dans
    /// `decisions`, qui arrête aussi un cycle (décision provisoire : conservé).
    fn prune_field(
        &self,
        field: ObjRef,
        page_ref: ObjRef,
        removed_widgets: &std::collections::HashSet<u32>,
        staged: &mut Vec<(ObjRef, Object, Object)>,
        decisions: &mut HashMap<u32, bool>,
        depth: usize,
    ) -> Result<bool, String> {
        if let Some(&decided) = decisions.get(&field.num) {
            return Ok(decided);
        }
        decisions.insert(field.num, true);
        if depth > MAX_FIELD_TREE_DEPTH {
            return Ok(true);
        }
        let Some(dict) = self
            .staged(field.num, staged)
            .ok()
            .and_then(|o| o.as_dict().cloned())
        else {
            return Ok(true);
        };

        let keep = if dict.get("Subtype").and_then(|s| s.as_name()) == Some("Widget") {
            let on_page = removed_widgets.contains(&field.num)
                || dict.get("P").and_then(|p| p.as_reference()).map(|p| p.num)
                    == Some(page_ref.num);
            !on_page
        } else {
            let (kids_ref, kids) = match dict.get("Kids") {
                Some(Object::Reference(r)) => (
                    Some(*r),
                    self.staged(r.num, staged)
                        .ok()
                        .and_then(|o| o.as_array().map(<[Object]>::to_vec))
                        .unwrap_or_default(),
                ),
                Some(Object::Array(items)) => (None, items.clone()),
                _ => (None, Vec::new()),
            };
            let mut kept = Vec::with_capacity(kids.len());
            for kid in &kids {
                let keep_kid = match kid.as_reference() {
                    Some(r) => self.prune_field(
                        r,
                        page_ref,
                        removed_widgets,
                        staged,
                        decisions,
                        depth + 1,
                    )?,
                    None => true,
                };
                if keep_kid {
                    kept.push(kid.clone());
                }
            }
            if kept.len() == kids.len() {
                true
            } else if kept.is_empty() {
                false
            } else {
                match kids_ref {
                    Some(r) => self.stage(staged, r, Object::Array(kept))?,
                    None => {
                        let mut updated = dict.clone();
                        updated.insert("Kids", Object::Array(kept));
                        self.stage(staged, field, Object::Dictionary(updated))?;
                    }
                }
                true
            }
        };
        decisions.insert(field.num, keep);
        Ok(keep)
    }

    /// Comme `resolve_current`, en tenant compte des modifications `staged`.
    fn resolve_staged(
        &self,
        obj: &Object,
        staged: &[(ObjRef, Object, Object)],
    ) -> Result<Object, String> {
        match obj {
            Object::Reference(r) => self.staged(r.num, staged),
            other => Ok(other.clone()),
        }
    }

    /// Ajoute au formulaire de cette session les champs `fields` de
    /// `source` (`/Fields`, `/CO`, `/DR` et `/DA` d'un `/AcroForm` source
    /// déjà restreint aux widgets des pages copiées, voir
    /// `acroform_for_widgets`), copiés avec `copy_map` et `rules` comme les
    /// pages : un widget copié retrouve ainsi son champ, que `/Fields`
    /// référence désormais (audit 2026-10-26 #25). Un formulaire est créé si
    /// la session n'en a pas.
    ///
    /// Un champ de premier niveau dont le nom `/T` existe déjà est renommé
    /// `nom_2`, `nom_3`… : deux champs de même nom complet partagent une seule
    /// valeur, et remplir le formulaire fusionné modifierait aussi l'autre
    /// document. Les entrées de `/DR` déjà présentes sous le même nom ne sont
    /// pas remplacées ; `/DA` n'est repris que si la session n'en a pas.
    fn import_form_fields(
        &mut self,
        source: &Document,
        fields: &Dictionary,
        copy_map: &mut HashMap<u32, u32>,
        rules: &CopyRules,
        staged: &mut Vec<(ObjRef, Object, Object)>,
    ) -> Result<(), String> {
        let source_list = |key: &str| {
            fields
                .get(key)
                .and_then(|o| source.get(o).ok())
                .and_then(|o| o.as_array().map(<[Object]>::to_vec))
                .unwrap_or_default()
        };
        let source_fields = source_list("Fields");
        if source_fields.is_empty() {
            return Ok(());
        }
        let source_co = source_list("CO");

        let (root_ref, acroform_ref, acroform) = self.acroform_slot(staged)?;
        let mut acroform = acroform.unwrap_or_default();

        let (fields_ref, mut dest_fields) = self.acroform_list(&acroform, "Fields", staged);
        let mut names: std::collections::HashSet<String> = dest_fields
            .iter()
            .filter_map(|f| self.resolve_staged(f, staged).ok())
            .filter_map(|f| {
                f.as_dict()
                    .and_then(|d| d.get("T"))
                    .and_then(|t| t.as_text_string())
            })
            .collect();
        for field in &source_fields {
            let copied = copy_object_recursive(
                source,
                field,
                &mut self.pending,
                &mut self.next_num,
                copy_map,
                rules,
            )?;
            if let Some(Object::Dictionary(dict)) = copied
                .as_reference()
                .and_then(|r| self.pending.get_mut(&r.num))
            {
                if let Some(name) = dict.get("T").and_then(|t| t.as_text_string()) {
                    let unique = (1..=names.len() + 1)
                        .map(|k| match k {
                            1 => name.clone(),
                            k => format!("{name}_{k}"),
                        })
                        .find(|candidate| !names.contains(candidate))
                        .unwrap_or_else(|| name.clone());
                    if unique != name {
                        dict.insert("T", Object::String(encode_text_string(&unique)));
                    }
                    names.insert(unique);
                }
            }
            dest_fields.push(copied);
        }
        self.stage_acroform_list(staged, &mut acroform, "Fields", fields_ref, dest_fields)?;

        if !source_co.is_empty() {
            let (co_ref, mut dest_co) = self.acroform_list(&acroform, "CO", staged);
            for entry in &source_co {
                dest_co.push(copy_object_recursive(
                    source,
                    entry,
                    &mut self.pending,
                    &mut self.next_num,
                    copy_map,
                    rules,
                )?);
            }
            self.stage_acroform_list(staged, &mut acroform, "CO", co_ref, dest_co)?;
        }

        if let Some(source_dr) = fields
            .get("DR")
            .and_then(|o| source.get(o).ok())
            .and_then(|o| o.as_dict().cloned())
        {
            let mut dr = acroform
                .get("DR")
                .and_then(|o| self.resolve_staged(o, staged).ok())
                .and_then(|o| o.as_dict().cloned())
                .unwrap_or_default();
            for (category, entries) in source_dr.iter() {
                let Some(entries) = source.get(entries).ok().and_then(|o| o.as_dict().cloned())
                else {
                    continue;
                };
                let mut merged = dr
                    .get(category.as_str())
                    .and_then(|o| self.resolve_staged(o, staged).ok())
                    .and_then(|o| o.as_dict().cloned())
                    .unwrap_or_default();
                for (name, value) in entries.iter() {
                    if merged.get(name.as_str()).is_none() {
                        let copied = copy_object_recursive(
                            source,
                            value,
                            &mut self.pending,
                            &mut self.next_num,
                            copy_map,
                            rules,
                        )?;
                        merged.insert(name.clone(), copied);
                    }
                }
                dr.insert(category.clone(), Object::Dictionary(merged));
            }
            acroform.insert("DR", Object::Dictionary(dr));
        }
        if acroform.get("DA").is_none() {
            if let Some(da) = fields.get("DA").and_then(|o| source.get(o).ok()) {
                acroform.insert("DA", da);
            }
        }

        self.stage_acroform(staged, root_ref, acroform_ref, acroform)
    }

    /// Opacité constante (`/ca`) appliquée au remplissage d'un surlignage —
    /// se rapproche du rendu "encre transparente" des vrais lecteurs (qui
    /// utilisent plutôt un mode de fusion `Multiply`, non géré ici, voir la
    /// doc de module) sans nécessiter de groupes de transparence.
    const HIGHLIGHT_FILL_ALPHA: f64 = 0.4;

    /// Ajoute une annotation `/Highlight` couvrant `rect` (`[x0 y0 x1 y1]`,
    /// espace page) sur la page `page_index`, avec un flux d'apparence
    /// (`/AP /N`) qui remplit ce rectangle de `color` (RGB 0.0-1.0) à
    /// `HIGHLIGHT_FILL_ALPHA` d'opacité (`/ca` d'un `ExtGState` référencé
    /// dans les `/Resources` du flux, voir `interp::apply_ext_gstate`) —
    /// sans quoi le texte sous le surlignage serait entièrement caché par
    /// un aplat opaque. `quad_points` (ISO 32000-1 §12.5.6.10, 8 nombres =
    /// 4 sommets, sens direct) : si vide, dérivé automatiquement des quatre
    /// coins de `rect`.
    pub fn add_highlight_annotation(
        &mut self,
        page_index: usize,
        rect: [f64; 4],
        color: (f32, f32, f32),
        quad_points: Vec<f64>,
    ) -> Result<(), String> {
        let page_ref = self.page_ref_at(page_index)?;

        let (x0, y0, x1, y1) = (
            rect[0].min(rect[2]),
            rect[1].min(rect[3]),
            rect[0].max(rect[2]),
            rect[1].max(rect[3]),
        );
        let width = (x1 - x0).max(1.0);
        let height = (y1 - y0).max(1.0);

        let quad = if quad_points.len() == 8 {
            quad_points
        } else {
            // Sens direct ISO 32000-1 §12.5.6.10 : coin haut-gauche, haut-droit,
            // bas-gauche, bas-droit.
            vec![x0, y1, x1, y1, x0, y0, x1, y0]
        };

        let gs_num = self.alloc_num();
        let mut gs_dict = Dictionary::new();
        gs_dict.insert("Type", Object::Name("ExtGState".to_string()));
        gs_dict.insert("ca", Object::Real(Self::HIGHLIGHT_FILL_ALPHA));
        self.pending.insert(gs_num, Object::Dictionary(gs_dict));

        let ap_num = self.alloc_num();
        let ap_content = format!(
            "/GS0 gs {:.3} {:.3} {:.3} rg 0 0 {width:.3} {height:.3} re f",
            color.0, color.1, color.2
        );
        let mut ap_resources = Dictionary::new();
        let mut ext_gstate_dict = Dictionary::new();
        ext_gstate_dict.insert("GS0", Object::Reference(ObjRef::new(gs_num, 0)));
        ap_resources.insert("ExtGState", Object::Dictionary(ext_gstate_dict));

        let mut ap_dict = Dictionary::new();
        ap_dict.insert("Type", Object::Name("XObject".to_string()));
        ap_dict.insert("Subtype", Object::Name("Form".to_string()));
        ap_dict.insert("Resources", Object::Dictionary(ap_resources));
        ap_dict.insert(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(width),
                Object::Real(height),
            ]),
        );
        let ap_stream = Object::Stream(Stream {
            dict: ap_dict,
            raw_data: ap_content.into_bytes(),
        });
        self.pending.insert(ap_num, ap_stream);

        let annot_num = self.alloc_num();
        let mut annot_dict = Dictionary::new();
        annot_dict.insert("Type", Object::Name("Annot".to_string()));
        annot_dict.insert("Subtype", Object::Name("Highlight".to_string()));
        annot_dict.insert(
            "Rect",
            Object::Array(vec![
                Object::Real(x0),
                Object::Real(y0),
                Object::Real(x1),
                Object::Real(y1),
            ]),
        );
        annot_dict.insert(
            "QuadPoints",
            Object::Array(quad.into_iter().map(Object::Real).collect()),
        );
        annot_dict.insert(
            "C",
            Object::Array(vec![
                Object::Real(color.0 as f64),
                Object::Real(color.1 as f64),
                Object::Real(color.2 as f64),
            ]),
        );
        let mut ap_ref_dict = Dictionary::new();
        ap_ref_dict.insert("N", Object::Reference(ObjRef::new(ap_num, 0)));
        annot_dict.insert("AP", Object::Dictionary(ap_ref_dict));
        self.pending
            .insert(annot_num, Object::Dictionary(annot_dict));

        self.append_to_annots(page_ref, ObjRef::new(annot_num, 0))?;
        Ok(())
    }

    /// Ajoute une annotation `/Underline` couvrant `rect` (Sprint 20) : une
    /// ligne tracée près du bas du rectangle, comme un vrai lecteur PDF.
    /// Partage `add_line_markup_annotation` avec `add_strikeout_annotation`
    /// — seule la position verticale de la ligne diffère.
    pub fn add_underline_annotation(
        &mut self,
        page_index: usize,
        rect: [f64; 4],
        color: (f32, f32, f32),
    ) -> Result<(), String> {
        self.add_line_markup_annotation("Underline", page_index, rect, color, 0.08)
    }

    /// Ajoute une annotation `/StrikeOut` couvrant `rect` (Sprint 20) : une
    /// ligne tracée au centre du rectangle.
    pub fn add_strikeout_annotation(
        &mut self,
        page_index: usize,
        rect: [f64; 4],
        color: (f32, f32, f32),
    ) -> Result<(), String> {
        self.add_line_markup_annotation("StrikeOut", page_index, rect, color, 0.5)
    }

    /// Construit une annotation de type "ligne tracée" (`/Underline` ou
    /// `/StrikeOut`, ISO 32000-1 §12.5.6.9/.10) : contrairement à
    /// `/Highlight` (rectangle rempli semi-transparent), l'apparence est un
    /// simple trait horizontal à `line_y_fraction` de la hauteur de `rect` —
    /// pas de vraie ligne de base connue pour une plage de caractères
    /// arbitraire (même limitation que `add_highlight_annotation`), la
    /// fraction est donc une approximation raisonnable plutôt qu'une mesure
    /// exacte.
    fn add_line_markup_annotation(
        &mut self,
        subtype: &str,
        page_index: usize,
        rect: [f64; 4],
        color: (f32, f32, f32),
        line_y_fraction: f64,
    ) -> Result<(), String> {
        let page_ref = self.page_ref_at(page_index)?;

        let (x0, y0, x1, y1) = (
            rect[0].min(rect[2]),
            rect[1].min(rect[3]),
            rect[0].max(rect[2]),
            rect[1].max(rect[3]),
        );
        let width = (x1 - x0).max(1.0);
        let height = (y1 - y0).max(1.0);
        let line_y = height * line_y_fraction;

        let ap_num = self.alloc_num();
        let ap_content = format!(
            "{:.3} {:.3} {:.3} RG 1 w 0 {line_y:.3} m {width:.3} {line_y:.3} l S",
            color.0, color.1, color.2
        );
        let mut ap_dict = Dictionary::new();
        ap_dict.insert("Type", Object::Name("XObject".to_string()));
        ap_dict.insert("Subtype", Object::Name("Form".to_string()));
        ap_dict.insert("Resources", Object::Dictionary(Dictionary::new()));
        ap_dict.insert(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(width),
                Object::Real(height),
            ]),
        );
        let ap_stream = Object::Stream(Stream {
            dict: ap_dict,
            raw_data: ap_content.into_bytes(),
        });
        self.pending.insert(ap_num, ap_stream);

        let annot_num = self.alloc_num();
        let mut annot_dict = Dictionary::new();
        annot_dict.insert("Type", Object::Name("Annot".to_string()));
        annot_dict.insert("Subtype", Object::Name(subtype.to_string()));
        annot_dict.insert(
            "Rect",
            Object::Array(vec![
                Object::Real(x0),
                Object::Real(y0),
                Object::Real(x1),
                Object::Real(y1),
            ]),
        );
        annot_dict.insert(
            "QuadPoints",
            Object::Array(
                vec![x0, y1, x1, y1, x0, y0, x1, y0]
                    .into_iter()
                    .map(Object::Real)
                    .collect(),
            ),
        );
        annot_dict.insert(
            "C",
            Object::Array(vec![
                Object::Real(color.0 as f64),
                Object::Real(color.1 as f64),
                Object::Real(color.2 as f64),
            ]),
        );
        let mut ap_ref_dict = Dictionary::new();
        ap_ref_dict.insert("N", Object::Reference(ObjRef::new(ap_num, 0)));
        annot_dict.insert("AP", Object::Dictionary(ap_ref_dict));
        self.pending
            .insert(annot_num, Object::Dictionary(annot_dict));

        self.append_to_annots(page_ref, ObjRef::new(annot_num, 0))?;
        Ok(())
    }

    /// Change la couleur et l'opacité de remplissage/trait d'une annotation
    /// déjà créée (#32, suite du Sprint 51 — poignées de déplacement/
    /// redimensionnement) : régénère entièrement son apparence (`/AP /N`)
    /// selon son `/Subtype`, en conservant sa géométrie actuelle (`/Rect`,
    /// jamais touché ici). `/Highlight` (rectangle rempli) utilise `/ca`
    /// (opacité de *remplissage*) sur un nouvel `ExtGState` — comme
    /// `add_highlight_annotation`, mais `opacity` remplace la constante
    /// `HIGHLIGHT_FILL_ALPHA` fixe. `/Underline`/`/StrikeOut` (ligne tracée)
    /// utilisent `/CA` (opacité de *trait*, pas de remplissage — ces deux
    /// types dessinent une ligne, jamais un aplat). `opacity` dans `[0.0,
    /// 1.0]`, clampée. **`/FreeText` non pris en charge** : contrairement
    /// aux trois autres, son apparence encode le texte affiché lui-même
    /// (pas seulement géométrie+couleur) — le régénérer sans perdre ce
    /// texte demanderait de le relire depuis le flux `/AP` existant, un
    /// vrai sous-morceau de travail distinct, hors périmètre de cette passe
    /// (voir sprint.md).
    pub fn set_annotation_style(
        &mut self,
        page_index: usize,
        annot_index: usize,
        color: (f32, f32, f32),
        opacity: f64,
    ) -> Result<(), String> {
        let refs = self.page_annotation_refs(page_index)?;
        let annot_ref = *refs.get(annot_index).ok_or_else(|| {
            format!(
                "annotation index {annot_index} out of bounds (0..{})",
                refs.len()
            )
        })?;

        let before = self.current(annot_ref.num)?;
        let mut dict = before
            .as_dict()
            .cloned()
            .ok_or_else(|| "annotation object is not a dictionary".to_string())?;

        let subtype = dict
            .get("Subtype")
            .and_then(|o| o.as_name())
            .unwrap_or("")
            .to_string();
        let rect_arr = dict
            .get("Rect")
            .and_then(|o| o.as_array())
            .filter(|r| r.len() >= 4)
            .ok_or_else(|| "annotation has no usable /Rect".to_string())?;
        let width = (num(&rect_arr[2]) - num(&rect_arr[0])).abs().max(1.0);
        let height = (num(&rect_arr[3]) - num(&rect_arr[1])).abs().max(1.0);
        let opacity = opacity.clamp(0.0, 1.0);

        let mut gs_dict = Dictionary::new();
        gs_dict.insert("Type", Object::Name("ExtGState".to_string()));
        let ap_content = match subtype.as_str() {
            "Highlight" => {
                gs_dict.insert("ca", Object::Real(opacity));
                format!(
                    "/GS0 gs {:.3} {:.3} {:.3} rg 0 0 {width:.3} {height:.3} re f",
                    color.0, color.1, color.2
                )
            }
            "Underline" | "StrikeOut" => {
                gs_dict.insert("CA", Object::Real(opacity));
                let line_y_fraction = if subtype == "Underline" { 0.08 } else { 0.5 };
                let line_y = height * line_y_fraction;
                format!(
                    "/GS0 gs {:.3} {:.3} {:.3} RG 1 w 0 {line_y:.3} m {width:.3} {line_y:.3} l S",
                    color.0, color.1, color.2
                )
            }
            other => {
                return Err(format!(
                    "set_annotation_style: unsupported annotation subtype '{other}' \
                     (only Highlight/Underline/StrikeOut)"
                ));
            }
        };

        let gs_num = self.alloc_num();
        self.pending.insert(gs_num, Object::Dictionary(gs_dict));

        let mut ap_resources = Dictionary::new();
        let mut ext_gstate_dict = Dictionary::new();
        ext_gstate_dict.insert("GS0", Object::Reference(ObjRef::new(gs_num, 0)));
        ap_resources.insert("ExtGState", Object::Dictionary(ext_gstate_dict));

        let ap_num = self.alloc_num();
        let mut ap_dict = Dictionary::new();
        ap_dict.insert("Type", Object::Name("XObject".to_string()));
        ap_dict.insert("Subtype", Object::Name("Form".to_string()));
        ap_dict.insert("Resources", Object::Dictionary(ap_resources));
        ap_dict.insert(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(width),
                Object::Real(height),
            ]),
        );
        let ap_stream = Object::Stream(Stream {
            dict: ap_dict,
            raw_data: ap_content.into_bytes(),
        });
        self.pending.insert(ap_num, ap_stream);

        dict.insert(
            "C",
            Object::Array(vec![
                Object::Real(color.0 as f64),
                Object::Real(color.1 as f64),
                Object::Real(color.2 as f64),
            ]),
        );
        let mut ap_ref_dict = Dictionary::new();
        ap_ref_dict.insert("N", Object::Reference(ObjRef::new(ap_num, 0)));
        dict.insert("AP", Object::Dictionary(ap_ref_dict));

        let after = Object::Dictionary(dict);
        self.commit(EditOp::new(vec![(annot_ref, before, after)]));
        Ok(())
    }

    /// Ajoute la référence `new_annot` à `/Annots` de la page/objet
    /// `page_ref` — que `/Annots` soit absent, un tableau inline dans le
    /// dictionnaire de page, ou une référence vers un objet tableau séparé
    /// (dans ce dernier cas, c'est cet objet séparé qui est mis à jour, pas
    /// le dictionnaire de page, pour ne rien casser d'autre qui le
    /// référencerait).
    fn append_to_annots(&mut self, page_ref: ObjRef, new_annot: ObjRef) -> Result<(), String> {
        let page_obj = self.current(page_ref.num)?;
        let mut page_dict = page_obj
            .as_dict()
            .cloned()
            .ok_or_else(|| "page object is not a dictionary".to_string())?;

        match page_dict.get("Annots").cloned() {
            Some(Object::Reference(annots_ref)) => {
                let before = self.current(annots_ref.num)?;
                let mut items = before.as_array().map(|a| a.to_vec()).unwrap_or_default();
                items.push(Object::Reference(new_annot));
                let after = Object::Array(items);
                self.commit(EditOp::new(vec![(annots_ref, before, after)]));
            }
            Some(Object::Array(items)) => {
                let before_page = Object::Dictionary(page_dict.clone());
                let mut items = items;
                items.push(Object::Reference(new_annot));
                page_dict.insert("Annots", Object::Array(items));
                let after_page = Object::Dictionary(page_dict);
                self.commit(EditOp::new(vec![(page_ref, before_page, after_page)]));
            }
            _ => {
                let before_page = Object::Dictionary(page_dict.clone());
                page_dict.insert("Annots", Object::Array(vec![Object::Reference(new_annot)]));
                let after_page = Object::Dictionary(page_dict);
                self.commit(EditOp::new(vec![(page_ref, before_page, after_page)]));
            }
        }
        Ok(())
    }

    /// Alloue un objet `/Font` `/Helvetica` minimal (pas de `/FontFile` :
    /// résolu par la substitution système de `pdf-core::font` au rendu,
    /// comme n'importe quel PDF référençant une police standard non
    /// intégrée) et le nom de ressource `/Helv` qui lui correspond dans les
    /// flux d'apparence générés par cette session.
    fn alloc_helvetica_font(&mut self) -> ObjRef {
        let num = self.alloc_num();
        let mut dict = Dictionary::new();
        dict.insert("Type", Object::Name("Font".to_string()));
        dict.insert("Subtype", Object::Name("Type1".to_string()));
        dict.insert("BaseFont", Object::Name("Helvetica".to_string()));
        dict.insert("Encoding", Object::Name("WinAnsiEncoding".to_string()));
        let r = ObjRef::new(num, 0);
        self.pending.insert(num, Object::Dictionary(dict));
        r
    }

    /// Construit le flux de contenu d'une apparence texte : un fond plein
    /// optionnel (`background`, ISO 32000-1 — sert au "masquer l'ancien" du
    /// remplacement par superposition, Sprint 17+ 6b) suivi du texte
    /// lui-même en Helvetica non intégrée (résolue par la substitution
    /// système au rendu, comme `alloc_helvetica_font`). Partagé par
    /// `add_free_text_annotation` (6a) et `replace_text_with_overlay` (6b) :
    /// les deux ne diffèrent que par la présence ou non d'un fond.
    fn build_text_appearance_content(
        width: f64,
        height: f64,
        text: &str,
        font_size: f64,
        text_color: (f32, f32, f32),
        background: Option<(f32, f32, f32)>,
    ) -> Vec<u8> {
        let mut content = Vec::new();
        if let Some((r, g, b)) = background {
            content.extend_from_slice(
                format!("{r:.3} {g:.3} {b:.3} rg 0 0 {width:.3} {height:.3} re f\n").as_bytes(),
            );
        }
        let baseline_y = (height - font_size).max(1.0) / 2.0 + font_size * 0.2;
        content.extend_from_slice(
            format!(
                "q\nBT\n/Helv {font_size:.2} Tf\n{:.3} {:.3} {:.3} rg\n2 {baseline_y:.2} Td\n(",
                text_color.0, text_color.1, text_color.2,
            )
            .as_bytes(),
        );
        content.extend_from_slice(&winansi_literal(text));
        content.extend_from_slice(b") Tj\nET\nQ");
        content
    }

    /// Ajoute une annotation `/FreeText` (Sprint 17+, 6a : "ajout de nouveau
    /// texte") sur la page `page_index`, avec une apparence réelle générée
    /// (pas seulement `/Contents`/`/DA`, que ce moteur ne synthétise pas au
    /// rendu — voir `set_form_field_value` pour la même contrainte côté
    /// formulaires). Gérée par l'éditeur au même titre que les surlignages :
    /// `remove_annotation` la retire, `undo`/`redo` s'appliquent normalement.
    pub fn add_free_text_annotation(
        &mut self,
        page_index: usize,
        rect: [f64; 4],
        text: &str,
        font_size: f64,
        text_color: (f32, f32, f32),
    ) -> Result<(), String> {
        self.add_text_overlay_annotation(page_index, rect, text, font_size, text_color, None)
    }

    /// Remplacement de texte existant par superposition (Sprint 17+, 6b) :
    /// "masquer l'ancien + redessiner", pas une édition chirurgicale du flux
    /// de contenu d'origine (6c, hors périmètre — voir sprint.md). Couvre
    /// `rect` d'un rectangle plein de `background` (typiquement le blanc de
    /// la page) puis dessine `text` par-dessus — une nouvelle annotation
    /// `/FreeText`, le contenu original sous-jacent n'est jamais modifié ni
    /// supprimé (il reste dans le flux de la page, simplement recouvert).
    pub fn replace_text_with_overlay(
        &mut self,
        page_index: usize,
        rect: [f64; 4],
        text: &str,
        font_size: f64,
        text_color: (f32, f32, f32),
        background: (f32, f32, f32),
    ) -> Result<(), String> {
        self.add_text_overlay_annotation(
            page_index,
            rect,
            text,
            font_size,
            text_color,
            Some(background),
        )
    }

    fn add_text_overlay_annotation(
        &mut self,
        page_index: usize,
        rect: [f64; 4],
        text: &str,
        font_size: f64,
        text_color: (f32, f32, f32),
        background: Option<(f32, f32, f32)>,
    ) -> Result<(), String> {
        let page_ref = self.page_ref_at(page_index)?;

        let (x0, y0, x1, y1) = (
            rect[0].min(rect[2]),
            rect[1].min(rect[3]),
            rect[0].max(rect[2]),
            rect[1].max(rect[3]),
        );
        let width = (x1 - x0).max(1.0);
        let height = (y1 - y0).max(1.0);

        let font_ref = self.alloc_helvetica_font();
        let mut font_res = Dictionary::new();
        font_res.insert("Helv", Object::Reference(font_ref));
        let mut resources = Dictionary::new();
        resources.insert("Font", Object::Dictionary(font_res));

        let content = Self::build_text_appearance_content(
            width, height, text, font_size, text_color, background,
        );

        let ap_num = self.alloc_num();
        let mut ap_dict = Dictionary::new();
        ap_dict.insert("Type", Object::Name("XObject".to_string()));
        ap_dict.insert("Subtype", Object::Name("Form".to_string()));
        ap_dict.insert(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(width),
                Object::Real(height),
            ]),
        );
        ap_dict.insert("Resources", Object::Dictionary(resources));
        let ap_stream = Object::Stream(Stream {
            dict: ap_dict,
            raw_data: content,
        });
        self.pending.insert(ap_num, ap_stream);

        let annot_num = self.alloc_num();
        let mut annot_dict = Dictionary::new();
        annot_dict.insert("Type", Object::Name("Annot".to_string()));
        annot_dict.insert("Subtype", Object::Name("FreeText".to_string()));
        annot_dict.insert(
            "Rect",
            Object::Array(vec![
                Object::Real(x0),
                Object::Real(y0),
                Object::Real(x1),
                Object::Real(y1),
            ]),
        );
        annot_dict.insert("Contents", Object::String(encode_text_string(text)));
        annot_dict.insert(
            "DA",
            Object::String(format!("/Helv {font_size:.2} Tf 0 g").into_bytes()),
        );
        let mut ap_ref_dict = Dictionary::new();
        ap_ref_dict.insert("N", Object::Reference(ObjRef::new(ap_num, 0)));
        annot_dict.insert("AP", Object::Dictionary(ap_ref_dict));
        self.pending
            .insert(annot_num, Object::Dictionary(annot_dict));

        self.append_to_annots(page_ref, ObjRef::new(annot_num, 0))?;
        Ok(())
    }

    /// Caviardage sécurisé de `rect` (espace page) sur `page_index` —
    /// distinct de `replace_text_with_overlay` (6b), qui masque
    /// visuellement mais laisse le contenu original extractible : voir la
    /// doc de module de `redact` pour ce que ça retire réellement (texte,
    /// chemins, images/formulaires dont la zone occupée croise `rect`) et
    /// les limites assumées de cette première passe (pas d'images en ligne,
    /// pas de descente dans les `XObject /Form`, retirés en bloc).
    ///
    /// Remplace entièrement `/Contents` par un unique nouveau flux (plutôt
    /// que de modifier en place un flux existant potentiellement partagé
    /// par tableau) et redessine un rectangle plein par-dessus pour le
    /// rendu. Retire aussi toute annotation dont `/Rect` intersecte `rect`
    /// (annotations `/FreeText`, widgets de formulaire remplis, liens…) —
    /// leur flux d'apparence (`/AP`) et leur valeur (`/V`) survivraient sinon
    /// au caviardage du flux de contenu (AUDIT_FIXES_2026-09-03.md #3).
    /// Échoue sans rien modifier si la page ne contient rien à retirer dans
    /// `rect` (ni contenu, ni annotation), ou si elle contient une image en
    /// ligne — voir `redact::redact_content_stream`.
    pub fn redact_region(&mut self, page_index: usize, rect: [f64; 4]) -> Result<(), String> {
        let page_ref = self.page_ref_at(page_index)?;

        let (x0, y0, x1, y1) = (
            rect[0].min(rect[2]),
            rect[1].min(rect[3]),
            rect[0].max(rect[2]),
            rect[1].max(rect[3]),
        );
        let target = redact::Rect::new(x0, y0, x1, y1);

        // Audit 2026-10-26 #3 : le contenu et les ressources étaient lus dans
        // le document *d'origine* (`self.doc.page_content`), jamais dans
        // l'état courant. Caviarder la zone A puis la zone B de la même page
        // produisait un flux « original − B » : la zone A réapparaissait dans
        // le fichier sauvegardé. Tout est désormais lu dans l'état courant.
        let page_obj = self.current(page_ref.num)?;
        let mut page_dict = page_obj
            .as_dict()
            .cloned()
            .ok_or_else(|| "page object is not a dictionary".to_string())?;
        let before_page = Object::Dictionary(page_dict.clone());
        let resources = self.page_resources(page_index, &page_dict)?;
        let content_bytes = self.current_page_content(&page_dict)?;
        let (mut new_content, redacted_content) =
            redact::redact_content_stream(&self.doc, &content_bytes, &resources, target)?;

        // Annotations dont `/Rect` intersecte la cible : sur-suppression
        // assumée, comme pour le flux de contenu — pas de tentative de
        // "rogner" une annotation partiellement dans la zone.
        let annot_refs = self.page_annotation_refs(page_index)?;
        let mut kept_annot_refs = Vec::new();
        let mut removed_annot_refs = Vec::new();
        for r in annot_refs {
            let obj = self.current(r.num)?;
            let intersects = obj
                .as_dict()
                .and_then(|d| d.get("Rect"))
                .and_then(|o| o.as_array())
                .filter(|arr| arr.len() >= 4)
                .map(|arr| {
                    redact::Rect::new(num(&arr[0]), num(&arr[1]), num(&arr[2]), num(&arr[3]))
                        .intersects(&target)
                })
                .unwrap_or(false);
            if intersects {
                removed_annot_refs.push(r);
            } else {
                kept_annot_refs.push(r);
            }
        }
        let redacted_something = redacted_content || !removed_annot_refs.is_empty();

        if !redacted_something {
            return Err("aucun contenu trouvé dans cette zone : rien à caviarder".to_string());
        }

        // Tout regroupé dans un seul `EditOp` (voir sa doc) pour qu'un
        // `undo` restaure le flux de contenu, `/Annots` et les champs de
        // formulaire touchés en un seul bloc.
        let mut modified: Vec<(ObjRef, Object, Object)> = Vec::new();

        // Audit 2026-10-26 #5 : la vignette de page (`/Thumb`) est une image
        // pré-rendue de la page entière, zone caviardée comprise.
        page_dict.remove("Thumb");

        if redacted_content {
            // Audit 2026-10-26 #5 : retirer un `Do` ne retirait que
            // l'opérateur ; le Form ou l'Image restait dans `/Resources
            // /XObject`, et la sauvegarde caviardée (qui copie tout ce que la
            // page référence) le recopiait. Le texte d'un Form XObject restait
            // ainsi extractible. Seuls les XObjects encore dessinés par un `Do`
            // conservé sont gardés. Le nouveau dictionnaire est écrit sur la
            // page elle-même : des ressources partagées avec d'autres pages ou
            // héritées d'un nœud parent ne sont jamais modifiées.
            let used = redact::xobject_names_used(&new_content)?;
            if let Some(filtered) = self.resources_without_unused_xobjects(&resources, &used)? {
                page_dict.insert("Resources", Object::Dictionary(filtered));
            }

            new_content.extend_from_slice(
                format!(
                    "\nq 0 0 0 rg {x0:.3} {y0:.3} {:.3} {:.3} re f Q",
                    x1 - x0,
                    y1 - y0
                )
                .as_bytes(),
            );
            let content_num = self.alloc_num();
            self.pending.insert(
                content_num,
                Object::Stream(Stream {
                    dict: Dictionary::new(),
                    raw_data: new_content,
                }),
            );
            page_dict.insert("Contents", Object::Reference(ObjRef::new(content_num, 0)));
        }

        if !removed_annot_refs.is_empty() {
            let new_annots =
                Object::Array(kept_annot_refs.into_iter().map(Object::Reference).collect());
            match page_dict.get("Annots").cloned() {
                Some(Object::Reference(annots_ref)) => {
                    let before_annots = self.current(annots_ref.num)?;
                    modified.push((annots_ref, before_annots, new_annots));
                }
                _ => {
                    page_dict.insert("Annots", new_annots);
                }
            }

            // Un widget de champ AcroForm référence son champ parent via
            // `/Parent` : retirer aussi la référence au widget dans
            // `/Kids` du champ, sinon un lecteur remonterait encore au
            // widget disparu (et à sa valeur `/V`) depuis le champ.
            let mut field_before: HashMap<u32, (ObjRef, Object)> = HashMap::new();
            let mut field_after: HashMap<u32, Object> = HashMap::new();
            for r in &removed_annot_refs {
                let obj = self.current(r.num)?;
                let Some(Object::Reference(parent_ref)) =
                    obj.as_dict().and_then(|d| d.get("Parent")).cloned()
                else {
                    continue;
                };
                let current_field = field_after
                    .get(&parent_ref.num)
                    .cloned()
                    .unwrap_or(self.current(parent_ref.num)?);
                field_before
                    .entry(parent_ref.num)
                    .or_insert_with(|| (parent_ref, current_field.clone()));
                let Some(field_dict) = current_field.as_dict() else {
                    continue;
                };
                let mut updated_field_dict = field_dict.clone();
                if let Some(Object::Array(kids)) = updated_field_dict.get("Kids").cloned() {
                    let new_kids: Vec<Object> = kids
                        .into_iter()
                        .filter(|k| k.as_reference() != Some(*r))
                        .collect();
                    updated_field_dict.insert("Kids", Object::Array(new_kids));
                }
                field_after.insert(parent_ref.num, Object::Dictionary(updated_field_dict));
            }
            for (field_num, after) in field_after {
                let (field_ref, before) = field_before.remove(&field_num).unwrap();
                modified.push((field_ref, before, after));
            }
        }

        modified.push((page_ref, before_page, Object::Dictionary(page_dict)));
        self.commit(EditOp::new(modified));
        Ok(())
    }

    /// Références (dans l'ordre de `/Annots`) des annotations de la page
    /// `page_index` — résout `/Annots` qu'il soit inline ou indirect, comme
    /// `append_to_annots`.
    fn page_annotation_refs(&self, page_index: usize) -> Result<Vec<ObjRef>, String> {
        let page_ref = self.page_ref_at(page_index)?;
        let page_obj = self.current(page_ref.num)?;
        let page_dict = page_obj
            .as_dict()
            .ok_or_else(|| "page object is not a dictionary".to_string())?;

        let annots = match page_dict.get("Annots") {
            Some(Object::Reference(r)) => self.current(r.num)?,
            Some(other) => other.clone(),
            None => return Ok(Vec::new()),
        };
        Ok(annots
            .as_array()
            .map(|items| items.iter().filter_map(|o| o.as_reference()).collect())
            .unwrap_or_default())
    }

    /// Retire l'annotation d'indice `annot_index` (dans l'ordre de
    /// `/Annots`) de la page `page_index` — l'objet annotation et son
    /// apparence restent alloués, orphelins (voir la doc de module sur le
    /// garbage collection), seule la référence dans `/Annots` disparaît.
    pub fn remove_annotation(
        &mut self,
        page_index: usize,
        annot_index: usize,
    ) -> Result<(), String> {
        let page_ref = self.page_ref_at(page_index)?;
        let refs = self.page_annotation_refs(page_index)?;
        if annot_index >= refs.len() {
            return Err(format!(
                "annotation index {annot_index} out of bounds (0..{})",
                refs.len()
            ));
        }

        let page_obj = self.current(page_ref.num)?;
        let page_dict = page_obj
            .as_dict()
            .cloned()
            .ok_or_else(|| "page object is not a dictionary".to_string())?;

        let mut new_refs = refs;
        new_refs.remove(annot_index);
        let new_array = Object::Array(new_refs.into_iter().map(Object::Reference).collect());

        match page_dict.get("Annots").cloned() {
            Some(Object::Reference(annots_ref)) => {
                let before = self.current(annots_ref.num)?;
                self.commit(EditOp::new(vec![(annots_ref, before, new_array)]));
            }
            _ => {
                let before_page = Object::Dictionary(page_dict.clone());
                let mut updated = page_dict;
                updated.insert("Annots", new_array);
                self.commit(EditOp::new(vec![(
                    page_ref,
                    before_page,
                    Object::Dictionary(updated),
                )]));
            }
        }
        Ok(())
    }

    /// Déplace/redimensionne l'annotation d'indice `annot_index` (même ordre
    /// que `remove_annotation`) de la page `page_index` vers `new_rect`
    /// (`[x0 y0 x1 y1]`, espace page, pas nécessairement normalisé) — #32
    /// (poignées de déplacement/redimensionnement). Ne touche qu'`/Rect` (et
    /// `/QuadPoints` s'il existe, remis à l'échelle affine depuis l'ancien
    /// `/Rect` vers le nouveau) : le flux d'apparence `/AP /N` n'est jamais
    /// régénéré, il reste dessiné à `origin (0,0)`-`BBox` puis mappé sur
    /// `/Rect` par `pdf_core::interp::resolve_normal_appearance` (ISO
    /// 32000-1 §12.5.5) — un déplacement (même taille) rend donc une
    /// translation exacte du contenu existant, un redimensionnement
    /// l'étire/le compresse pour tenir dans le nouveau rectangle (pas de
    /// retour à la ligne recalculé pour `/FreeText`, approximation
    /// acceptable comme le reste de ce moteur pour ce type d'opération).
    pub fn set_annotation_rect(
        &mut self,
        page_index: usize,
        annot_index: usize,
        new_rect: [f64; 4],
    ) -> Result<(), String> {
        let refs = self.page_annotation_refs(page_index)?;
        let annot_ref = *refs.get(annot_index).ok_or_else(|| {
            format!(
                "annotation index {annot_index} out of bounds (0..{})",
                refs.len()
            )
        })?;

        let before = self.current(annot_ref.num)?;
        let mut dict = before
            .as_dict()
            .cloned()
            .ok_or_else(|| "annotation object is not a dictionary".to_string())?;

        let old_rect = dict
            .get("Rect")
            .and_then(|o| o.as_array())
            .filter(|r| r.len() >= 4)
            .map(|r| [num(&r[0]), num(&r[1]), num(&r[2]), num(&r[3])])
            .unwrap_or(new_rect);

        let (x0, y0, x1, y1) = (
            new_rect[0].min(new_rect[2]),
            new_rect[1].min(new_rect[3]),
            new_rect[0].max(new_rect[2]),
            new_rect[1].max(new_rect[3]),
        );
        dict.insert(
            "Rect",
            Object::Array(vec![
                Object::Real(x0),
                Object::Real(y0),
                Object::Real(x1),
                Object::Real(y1),
            ]),
        );

        // Audit 2026-10-26 #21 : `chunks(2)` puis `pair[1]` paniquait sur un
        // `/QuadPoints` de longueur impaire (PDF tiers mal formé). Paires
        // exactes désormais, et seuls les
        // quadrilatères complets (8 nombres) sont repris ; sans aucun, la clé
        // est retirée et le lecteur se rabat sur `/Rect`.
        if let Some(Object::Array(quad)) = dict.get("QuadPoints").cloned() {
            let (ox0, oy0, ox1, oy1) = (old_rect[0], old_rect[1], old_rect[2], old_rect[3]);
            let (ow, oh) = ((ox1 - ox0).max(1e-6), (oy1 - oy0).max(1e-6));
            let complete = quad.len() - quad.len() % 8;
            let rescaled: Vec<Object> = quad[..complete]
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|[x, y]| {
                    let px = num(x);
                    let py = num(y);
                    let fx = (px - ox0) / ow;
                    let fy = (py - oy0) / oh;
                    [
                        Object::Real(x0 + fx * (x1 - x0)),
                        Object::Real(y0 + fy * (y1 - y0)),
                    ]
                })
                .collect();
            if rescaled.is_empty() {
                dict.remove("QuadPoints");
            } else {
                dict.insert("QuadPoints", Object::Array(rescaled));
            }
        }

        let after = Object::Dictionary(dict);
        self.commit(EditOp::new(vec![(annot_ref, before, after)]));
        Ok(())
    }

    /// Liste les champs de formulaire texte (`/FT /Tx`) de `/AcroForm/Fields`
    /// (même périmètre qu'un seul niveau que `find_form_field`/
    /// `set_form_field_value` — voir la doc de module) : assez d'information
    /// pour que `pdf-app`/`pdf-ui` proposent un clic sur le champ affiché à
    /// l'écran sans dupliquer la logique de résolution `/AcroForm`. Lit la
    /// valeur courante via `current` (pas `doc.resolve`) pour refléter un
    /// `set_form_field_value` déjà en attente dans cette session.
    pub fn form_fields(&self) -> Result<Vec<FormFieldInfo>, String> {
        let fields = self.current_top_level_fields()?;
        let field_refs = &fields[..];

        let mut out = Vec::new();
        for field_obj in field_refs {
            let Object::Reference(r) = field_obj else {
                continue;
            };
            let resolved = self.current(r.num)?;
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            if dict.get("FT").and_then(|o| o.as_name()) != Some("Tx") {
                continue; // Cases à cocher/boutons radio/listes hors périmètre, voir doc de module.
            }
            let Some(name) = dict.get("T").and_then(|o| o.as_text_string()) else {
                continue;
            };
            let Some(rect_arr) = dict
                .get("Rect")
                .and_then(|o| o.as_array())
                .filter(|r| r.len() >= 4)
            else {
                continue;
            };
            let rect = [
                num(&rect_arr[0]),
                num(&rect_arr[1]),
                num(&rect_arr[2]),
                num(&rect_arr[3]),
            ];
            let value = dict
                .get("V")
                .and_then(|o| o.as_text_string())
                .unwrap_or_default();
            out.push(FormFieldInfo {
                obj_ref: *r,
                name,
                rect,
                value,
            });
        }
        Ok(out)
    }

    /// Trouve le champ `/AcroForm/Fields` de nom `/T` == `field_name`
    /// (correspondance directe, un seul niveau — voir la doc de module) et
    /// renvoie sa référence d'objet.
    fn find_form_field(&self, field_name: &str) -> Result<ObjRef, String> {
        for field_obj in self.current_top_level_fields()? {
            let Object::Reference(r) = field_obj else {
                continue;
            };
            let resolved = self.current(r.num)?;
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            if dict.get("T").and_then(|o| o.as_text_string()) == Some(field_name.to_string()) {
                return Ok(r);
            }
        }
        Err(format!("no form field named '{field_name}'"))
    }

    /// Fixe la valeur (`/V`) du champ de formulaire texte `field_name` et
    /// régénère son apparence (`/AP /N`) pour que la nouvelle valeur soit
    /// effectivement visible au rendu (`pdf-core::interp` ne synthétise pas
    /// d'apparence à partir de `/V`/`/DA` par lui-même, contrairement à
    /// certains lecteurs avec `/NeedAppearances` — voir la doc de module).
    pub fn set_form_field_value(&mut self, field_name: &str, value: &str) -> Result<(), String> {
        let field_ref = self.find_form_field(field_name)?;
        let before = self.current(field_ref.num)?;
        let mut field_dict = before
            .as_dict()
            .cloned()
            .ok_or_else(|| "form field object is not a dictionary".to_string())?;

        self.set_single_line_text_appearance(&mut field_dict, value)?;
        field_dict.insert("V", Object::String(encode_text_string(value)));

        let after = Object::Dictionary(field_dict);
        self.commit(EditOp::new(vec![(field_ref, before, after)]));
        Ok(())
    }

    /// Régénère `/AP /N` de `field_dict` pour afficher `text` sur une seule
    /// ligne (police Helvetica non intégrée, taille dérivée de la hauteur de
    /// `/Rect`) — factorise ce qui était dupliqué entre `set_form_field_value`
    /// (champ texte `/Tx`) et `set_choice_field_value` (champ liste/menu
    /// `/Ch`, #43 suite) : les deux affichent un texte simple, seule la
    /// source de ce texte diffère (saisie libre vs option choisie dans
    /// `/Opt`). Insère `/AP` dans `field_dict` mais ne fixe **pas** `/V` —
    /// à l'appelant, la sémantique diffère entre les deux (chaîne littérale
    /// pour `/Tx`, contrainte à une valeur de `/Opt` pour `/Ch`).
    fn set_single_line_text_appearance(
        &mut self,
        field_dict: &mut Dictionary,
        text: &str,
    ) -> Result<(), String> {
        let rect = field_dict
            .get("Rect")
            .and_then(|o| o.as_array())
            .filter(|r| r.len() >= 4)
            .map(|r| [num(&r[0]), num(&r[1]), num(&r[2]), num(&r[3])])
            .ok_or_else(|| "form field has no usable /Rect".to_string())?;
        let width = (rect[2] - rect[0]).abs().max(1.0);
        let height = (rect[3] - rect[1]).abs().max(1.0);
        let font_size = (height * 0.7).clamp(6.0, 18.0);

        let font_ref = self.alloc_helvetica_font();
        let ap_num = self.alloc_num();
        let baseline_y = (height - font_size).max(1.0) / 2.0 + font_size * 0.2;
        let mut ap_content =
            format!("/Tx BMC\nq\nBT\n/Helv {font_size:.2} Tf\n0 0 0 rg\n2 {baseline_y:.2} Td\n(")
                .into_bytes();
        ap_content.extend_from_slice(&winansi_literal(text));
        ap_content.extend_from_slice(b") Tj\nET\nQ\nEMC");
        let mut font_res = Dictionary::new();
        font_res.insert("Helv", Object::Reference(font_ref));
        let mut resources = Dictionary::new();
        resources.insert("Font", Object::Dictionary(font_res));

        let mut ap_dict = Dictionary::new();
        ap_dict.insert("Type", Object::Name("XObject".to_string()));
        ap_dict.insert("Subtype", Object::Name("Form".to_string()));
        ap_dict.insert(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Real(width),
                Object::Real(height),
            ]),
        );
        ap_dict.insert("Resources", Object::Dictionary(resources));
        let ap_stream = Object::Stream(Stream {
            dict: ap_dict,
            raw_data: ap_content,
        });
        self.pending.insert(ap_num, ap_stream);

        let mut ap_ref_dict = Dictionary::new();
        ap_ref_dict.insert("N", Object::Reference(ObjRef::new(ap_num, 0)));
        field_dict.insert("AP", Object::Dictionary(ap_ref_dict));
        Ok(())
    }

    /// Liste les champs liste/menu déroulant (`/FT /Ch`) de
    /// `/AcroForm/Fields` — le dernier sous-cas de #43. Une option par
    /// élément de `/Opt` : soit une chaîne directe, soit un tableau à 2
    /// éléments (ISO 32000-1 §12.7.4.4) — dans les deux cas, seul le
    /// **premier** élément est utilisé comme libellé affiché **et** comme
    /// valeur écrite dans `/V` (`set_choice_field_value`), ce qui correspond
    /// à ce que produit reportlab en pratique (`/V` égal au premier élément
    /// de la paire `/Opt`, pas au second) — voir le fixture
    /// `acroform_choice.pdf`. **Exclut les champs `MultiSelect`** (`Ff` bit
    /// 22) : une sélection unique par indice n'a pas de sens pour eux.
    pub fn choice_fields(&self) -> Result<Vec<ChoiceFieldInfo>, String> {
        let fields = self.current_top_level_fields()?;
        let field_refs = &fields[..];

        const MULTISELECT_FLAG: i64 = 1 << 21; // Bit 22, ISO 32000-1 tableau 228.
        let mut out = Vec::new();
        for field_obj in field_refs {
            let Object::Reference(r) = field_obj else {
                continue;
            };
            let resolved = self.current(r.num)?;
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            if dict.get("FT").and_then(|o| o.as_name()) != Some("Ch") {
                continue;
            }
            if dict.get("Ff").and_then(|o| o.as_int()).unwrap_or(0) & MULTISELECT_FLAG != 0 {
                continue;
            }
            let Some(name) = dict.get("T").and_then(|o| o.as_text_string()) else {
                continue;
            };
            let Some(rect_arr) = dict
                .get("Rect")
                .and_then(|o| o.as_array())
                .filter(|r| r.len() >= 4)
            else {
                continue;
            };
            let rect = [
                num(&rect_arr[0]),
                num(&rect_arr[1]),
                num(&rect_arr[2]),
                num(&rect_arr[3]),
            ];
            let Some(opt) = dict.get("Opt").and_then(|o| o.as_array()) else {
                continue;
            };
            let options: Vec<String> = opt
                .iter()
                .filter_map(|entry| match entry {
                    Object::String(_) => entry.as_text_string().map(|s| s.to_string()),
                    Object::Array(pair) => pair
                        .first()
                        .and_then(|o| o.as_text_string())
                        .map(|s| s.to_string()),
                    _ => None,
                })
                .collect();
            if options.is_empty() {
                continue;
            }
            let selected_index = dict
                .get("V")
                .and_then(|o| o.as_text_string())
                .and_then(|v| options.iter().position(|opt| opt.as_str() == v));
            out.push(ChoiceFieldInfo {
                obj_ref: *r,
                name,
                rect,
                options,
                selected_index,
            });
        }
        Ok(out)
    }

    /// Sélectionne l'option `option_index` du champ liste/menu déroulant
    /// `field_name` (voir `choice_fields`) : régénère l'apparence pour
    /// afficher son libellé et fixe `/V` à ce même libellé (voir la doc de
    /// `choice_fields` sur pourquoi le libellé plutôt qu'une valeur d'export
    /// séparée).
    pub fn set_choice_field_value(
        &mut self,
        field_name: &str,
        option_index: usize,
    ) -> Result<(), String> {
        let field_ref = self.find_form_field(field_name)?;
        let before = self.current(field_ref.num)?;
        let mut field_dict = before
            .as_dict()
            .cloned()
            .ok_or_else(|| "form field object is not a dictionary".to_string())?;

        let opt = field_dict
            .get("Opt")
            .and_then(|o| o.as_array())
            .ok_or_else(|| format!("field '{field_name}' has no /Opt"))?;
        // `/V` reprend tels quels les octets de l'option (audit 2026-10-26
        // #22) : réencoder le libellé décodé changerait la valeur dès qu'elle
        // n'est pas en ASCII, et le lecteur ne la retrouverait plus dans
        // `/Opt`.
        let value = opt
            .get(option_index)
            .and_then(|entry| match entry {
                Object::String(_) => Some(entry.clone()),
                Object::Array(pair) => pair
                    .first()
                    .filter(|o| matches!(o, Object::String(_)))
                    .cloned(),
                _ => None,
            })
            .ok_or_else(|| {
                format!("option index {option_index} out of bounds for '{field_name}'")
            })?;
        let label = value.as_text_string().unwrap_or_default();

        self.set_single_line_text_appearance(&mut field_dict, &label)?;
        field_dict.insert("V", value);

        let after = Object::Dictionary(field_dict);
        self.commit(EditOp::new(vec![(field_ref, before, after)]));
        Ok(())
    }

    /// Liste les cases à cocher (`/FT /Btn`) de `/AcroForm/Fields` qui sont
    /// leur propre annotation-widget (`/Rect` présent directement sur le
    /// dictionnaire de champ, pas seulement sur des `/Kids`) — #43 (suite),
    /// la même limite volontaire qu'`find_form_field`/`form_fields` : un seul
    /// niveau, pas de résolution de groupe. **Exclut les boutons radio
    /// groupés** (plusieurs `/Kids`, un widget par option, chacun sans
    /// `/Rect` propre au niveau du champ parent) et les boutons-poussoir
    /// (`Ff` bit `Pushbutton`, pas de notion de coché/décoché) : ni les uns
    /// ni les autres n'ont de `/Rect` exploitable ici pour les premiers, ou
    /// de sémantique on/off pour les seconds — `on_state` reste `None` et le
    /// champ est alors ignoré par `checkbox_fields` (voir le filtre
    /// ci-dessous).
    pub fn checkbox_fields(&self) -> Result<Vec<CheckboxFieldInfo>, String> {
        let fields = self.current_top_level_fields()?;
        let field_refs = &fields[..];

        let mut out = Vec::new();
        for field_obj in field_refs {
            let Object::Reference(r) = field_obj else {
                continue;
            };
            let resolved = self.current(r.num)?;
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            if dict.get("FT").and_then(|o| o.as_name()) != Some("Btn") {
                continue;
            }
            const PUSHBUTTON_FLAG: i64 = 1 << 16; // Bit 17, ISO 32000-1 tableau 226.
            if dict.get("Ff").and_then(|o| o.as_int()).unwrap_or(0) & PUSHBUTTON_FLAG != 0 {
                continue;
            }
            let Some(name) = dict.get("T").and_then(|o| o.as_text_string()) else {
                continue;
            };
            let Some(rect_arr) = dict
                .get("Rect")
                .and_then(|o| o.as_array())
                .filter(|r| r.len() >= 4)
            else {
                continue; // Vraisemblablement un bouton radio groupé (/Kids), voir doc.
            };
            let rect = [
                num(&rect_arr[0]),
                num(&rect_arr[1]),
                num(&rect_arr[2]),
                num(&rect_arr[3]),
            ];
            let Some(on_state) = Self::button_on_state(self, dict) else {
                continue; // /AP /N absent ou sans état autre que /Off : rien à cocher.
            };
            let checked = dict.get("AS").and_then(|o| o.as_name()) == Some(on_state.as_str());
            out.push(CheckboxFieldInfo {
                obj_ref: *r,
                name,
                rect,
                checked,
                on_state,
            });
        }
        Ok(out)
    }

    /// Nom (autre que `/Off`) du premier état trouvé dans le dictionnaire
    /// d'apparences `/AP /N` d'une case à cocher — ISO 32000-1 §12.5.6.19 :
    /// pour une case à cocher (par opposition à un champ texte), `/AP /N`
    /// est un dictionnaire d'états plutôt qu'un flux unique directement.
    fn button_on_state(session: &EditSession, dict: &Dictionary) -> Option<String> {
        let ap = dict.get("AP")?;
        let ap_dict = match ap {
            Object::Dictionary(d) => d.clone(),
            Object::Reference(r) => session
                .current(r.num)
                .ok()
                .and_then(|o| o.as_dict().cloned())?,
            _ => return None,
        };
        let n = ap_dict.get("N")?;
        let n_dict = match n {
            Object::Dictionary(d) => d.clone(),
            Object::Reference(r) => session
                .current(r.num)
                .ok()
                .and_then(|o| o.as_dict().cloned())?,
            _ => return None,
        };
        let state = n_dict.iter().find(|(k, _)| k.as_str() != "Off");
        state.map(|(k, _)| k.to_string())
    }

    /// Coche/décoche la case `field_name` (voir `checkbox_fields`) : fixe
    /// `/AS` (état d'apparence affiché, résolu par
    /// `pdf_core::interp::resolve_normal_appearance` contre le dictionnaire
    /// d'états déjà présent dans `/AP /N` — pas besoin de le régénérer,
    /// contrairement à `set_form_field_value` pour le texte) et `/V` (valeur
    /// du champ, ISO 32000-1 §12.7.4.2.3) au même nom d'état, ou à `/Off`
    /// pour décocher.
    pub fn set_checkbox_field_value(
        &mut self,
        field_name: &str,
        checked: bool,
    ) -> Result<(), String> {
        let field_ref = self.find_form_field(field_name)?;
        let before = self.current(field_ref.num)?;
        let mut field_dict = before
            .as_dict()
            .cloned()
            .ok_or_else(|| "form field object is not a dictionary".to_string())?;

        let on_state = Self::button_on_state(self, &field_dict).ok_or_else(|| {
            format!("field '{field_name}' has no usable /AP /N appearance states")
        })?;
        let state = if checked {
            Object::Name(on_state)
        } else {
            Object::Name("Off".to_string())
        };
        field_dict.insert("AS", state.clone());
        field_dict.insert("V", state);

        let after = Object::Dictionary(field_dict);
        self.commit(EditOp::new(vec![(field_ref, before, after)]));
        Ok(())
    }

    /// Liste les groupes de boutons radio (`/FT /Btn` avec le bit `Ff`
    /// `Radio` posé et `/Kids` non vide) de `/AcroForm/Fields` — le
    /// complément de `checkbox_fields`, qui les exclut délibérément (leur
    /// `/Rect` n'existe qu'au niveau de chaque `/Kids`, pas du champ parent).
    /// Une option par widget-enfant, chacune avec son propre `/Rect` et son
    /// propre état "coché" `on_state` (ex. `"red"`/`"blue"`, distinct d'une
    /// option à l'autre contrairement à une case à cocher) — `selected`
    /// reflète l'`/AS` de ce widget précis, pas le `/V` du champ parent
    /// [redondant en théorie dans un PDF bien formé, mais lire `/AS` évite
    /// de dépendre de la cohérence entre les deux].
    pub fn radio_groups(&self) -> Result<Vec<RadioGroupInfo>, String> {
        let fields = self.current_top_level_fields()?;
        let field_refs = &fields[..];

        const RADIO_FLAG: i64 = 1 << 15; // Bit 16, ISO 32000-1 tableau 226.
        let mut out = Vec::new();
        for field_obj in field_refs {
            let Object::Reference(field_ref) = field_obj else {
                continue;
            };
            let resolved = self.current(field_ref.num)?;
            let Some(dict) = resolved.as_dict() else {
                continue;
            };
            if dict.get("FT").and_then(|o| o.as_name()) != Some("Btn") {
                continue;
            }
            if dict.get("Ff").and_then(|o| o.as_int()).unwrap_or(0) & RADIO_FLAG == 0 {
                continue;
            }
            let Some(name) = dict.get("T").and_then(|o| o.as_text_string()) else {
                continue;
            };
            let Some(kids) = dict.get("Kids").and_then(|o| o.as_array()) else {
                continue; // Pas un vrai groupe (0 ou 1 widget) : rien à proposer.
            };

            let mut options = Vec::new();
            for kid_obj in kids {
                let Object::Reference(kid_ref) = kid_obj else {
                    continue;
                };
                let Ok(kid) = self.current(kid_ref.num) else {
                    continue;
                };
                let Some(kid_dict) = kid.as_dict() else {
                    continue;
                };
                let Some(rect_arr) = kid_dict
                    .get("Rect")
                    .and_then(|o| o.as_array())
                    .filter(|r| r.len() >= 4)
                else {
                    continue;
                };
                let rect = [
                    num(&rect_arr[0]),
                    num(&rect_arr[1]),
                    num(&rect_arr[2]),
                    num(&rect_arr[3]),
                ];
                let Some(on_state) = Self::button_on_state(self, kid_dict) else {
                    continue;
                };
                let selected =
                    kid_dict.get("AS").and_then(|o| o.as_name()) == Some(on_state.as_str());
                options.push(RadioOptionInfo {
                    obj_ref: *kid_ref,
                    rect,
                    on_state,
                    selected,
                });
            }
            if options.is_empty() {
                continue;
            }
            out.push(RadioGroupInfo {
                field_ref: *field_ref,
                name,
                options,
            });
        }
        Ok(out)
    }

    /// Sélectionne l'option `option_index` du groupe de boutons radio
    /// `field_name` (voir `radio_groups`) : fixe `/V` du champ parent à
    /// l'état "coché" de cette option, et `/AS` de **chaque** widget-enfant
    /// à son propre état "coché" si c'est l'option choisie, `/Off` sinon
    /// (ISO 32000-1 §12.7.4.2.3 — un seul widget du groupe reste visuellement
    /// coché). Un seul `EditOp`/entrée d'annulation pour tout le groupe.
    pub fn set_radio_group_value(
        &mut self,
        field_name: &str,
        option_index: usize,
    ) -> Result<(), String> {
        let field_ref = self.find_form_field(field_name)?;
        let field_before = self.current(field_ref.num)?;
        let mut field_dict = field_before
            .as_dict()
            .cloned()
            .ok_or_else(|| "form field object is not a dictionary".to_string())?;
        let kids = field_dict
            .get("Kids")
            .and_then(|o| o.as_array())
            .map(|a| a.to_vec())
            .ok_or_else(|| format!("field '{field_name}' has no /Kids (not a radio group)"))?;

        let mut modified = Vec::new();
        let mut chosen_on_state = None;
        for (i, kid_obj) in kids.iter().enumerate() {
            let Object::Reference(kid_ref) = kid_obj else {
                continue;
            };
            let kid_before = self.current(kid_ref.num)?;
            let mut kid_dict = kid_before
                .as_dict()
                .cloned()
                .ok_or_else(|| "radio widget object is not a dictionary".to_string())?;
            let on_state = Self::button_on_state(self, &kid_dict)
                .ok_or_else(|| format!("radio widget {} has no usable /AP /N", kid_ref.num))?;
            let is_chosen = i == option_index;
            if is_chosen {
                chosen_on_state = Some(on_state.clone());
            }
            let as_state = if is_chosen {
                Object::Name(on_state)
            } else {
                Object::Name("Off".to_string())
            };
            kid_dict.insert("AS", as_state);
            modified.push((*kid_ref, kid_before, Object::Dictionary(kid_dict)));
        }
        let chosen_on_state = chosen_on_state.ok_or_else(|| {
            format!("option index {option_index} out of bounds for '{field_name}'")
        })?;

        field_dict.insert("V", Object::Name(chosen_on_state));
        modified.push((field_ref, field_before, Object::Dictionary(field_dict)));

        self.commit(EditOp::new(modified));
        Ok(())
    }

    /// Matérialise l'arbre `/Pages` courant en une seule liste plate (un
    /// unique nœud `/Pages` listant directement toutes les pages en
    /// `/Kids`), en "cuisant" en dur sur chaque page les attributs qu'elle
    /// héritait éventuellement d'un ancêtre (`/MediaBox`, `/Rotate`,
    /// `/Resources`) — Sprint 15-16 : les opérations de manipulation de
    /// pages (insertion/suppression/déplacement) ont besoin d'un point
    /// unique où modifier l'ordre, quelle que soit la forme (potentiellement
    /// arborescente, avec plusieurs niveaux de `/Pages` intermédiaires) de
    /// l'arbre d'origine — une pratique courante des bibliothèques
    /// d'édition PDF plutôt qu'une manipulation chirurgicale de l'arbre
    /// existant, qui serait bien plus complexe pour un bénéfice minime.
    ///
    /// Ne fait rien au-delà du premier appel (`page_tree` déjà renseigné) :
    /// retourne la liste des modifications de **cette** invocation
    /// seulement (vide si l'arbre était déjà aplati), pour que l'appelant
    /// (la première opération de manipulation de page de la session) les
    /// inclue dans son propre `EditOp` — un `undo` de cette première
    /// opération doit aussi annuler l'aplatissement, pas seulement son
    /// propre effet.
    fn ensure_flat_page_tree(&mut self) -> Result<Vec<(ObjRef, Object, Object)>, String> {
        if self.page_tree.is_some() {
            return Ok(Vec::new());
        }

        let pages = self.doc.pages().map_err(|e| e.to_string())?;
        let pages_node_num = self.alloc_num();
        let pages_node_ref = ObjRef::new(pages_node_num, 0);

        let mut order = Vec::with_capacity(pages.len());
        let mut modified = Vec::with_capacity(pages.len() + 1);

        for page in &pages {
            let page_ref = page.object_ref.ok_or_else(|| {
                "page tree contains an inline page dictionary (not supported for page manipulation)"
                    .to_string()
            })?;
            let before = self.current(page_ref.num)?;
            let mut dict = before
                .as_dict()
                .cloned()
                .ok_or_else(|| "page object is not a dictionary".to_string())?;
            dict.insert("Type", Object::Name("Page".to_string()));
            dict.insert("Parent", Object::Reference(pages_node_ref));
            dict.insert(
                "MediaBox",
                Object::Array(page.media_box.iter().map(|&n| Object::Real(n)).collect()),
            );
            dict.insert("Rotate", Object::Integer(page.rotate as i64));
            // Ressources propres à la page dans l'état *courant* conservées
            // telles quelles : un caviardage a pu les réécrire (XObjects
            // retirés, audit 2026-10-26 #5), et `page.resources` vient de
            // l'arbre d'origine. Seules des ressources héritées d'un nœud
            // parent sont recopiées sur la page, puisque ce parent disparaît.
            if dict.get("Resources").is_none() {
                dict.insert("Resources", Object::Dictionary(page.resources.clone()));
            }
            // Lu sur le dictionnaire d'avant : `/Parent` y désigne encore
            // l'arbre d'origine.
            if dict.get("CropBox").is_none() {
                let original = before.as_dict().cloned().unwrap_or_default();
                if let Some(crop_box) =
                    inherited_attribute(&original, "CropBox", |o| self.resolve_current(o).ok())
                {
                    dict.insert("CropBox", crop_box);
                }
            }
            let after = Object::Dictionary(dict);
            modified.push((page_ref, before, after));
            order.push(page_ref);
        }

        let root_ref = self
            .doc
            .trailer()
            .get("Root")
            .and_then(|o| o.as_reference())
            .ok_or_else(|| "trailer /Root is not an indirect reference".to_string())?;
        let before_root = self.current(root_ref.num)?;
        let mut root_dict = before_root
            .as_dict()
            .cloned()
            .ok_or_else(|| "/Root is not a dictionary".to_string())?;
        root_dict.insert("Pages", Object::Reference(pages_node_ref));
        let after_root = Object::Dictionary(root_dict);
        modified.push((root_ref, before_root, after_root));

        let mut pages_dict = Dictionary::new();
        pages_dict.insert("Type", Object::Name("Pages".to_string()));
        pages_dict.insert(
            "Kids",
            Object::Array(order.iter().map(|&r| Object::Reference(r)).collect()),
        );
        pages_dict.insert("Count", Object::Integer(order.len() as i64));
        // Objet flambant neuf : jamais annulé par un `undo` (voir la doc de
        // module) — seules les entrées de `modified` ci-dessus (objets déjà
        // existants modifiés) portent la sémantique undo/redo.
        self.pending
            .insert(pages_node_num, Object::Dictionary(pages_dict));

        self.page_tree = Some(PageTreeState {
            pages_node_ref,
            order,
        });
        self.flat_pages_node = Some(pages_node_ref);
        Ok(modified)
    }

    /// Réécrit `/Kids`/`/Count` du nœud `/Pages` aplati pour refléter
    /// `new_order`, et pousse cette modification dans `modified` — partagé
    /// par toutes les opérations de manipulation de page ci-dessous.
    fn update_page_order(
        &mut self,
        new_order: Vec<ObjRef>,
        modified: &mut Vec<(ObjRef, Object, Object)>,
    ) -> Result<(), String> {
        let pages_node_ref = self.page_tree.as_ref().unwrap().pages_node_ref;
        let before = self.current(pages_node_ref.num)?;
        let mut dict = before
            .as_dict()
            .cloned()
            .ok_or_else(|| "flat pages node is not a dictionary".to_string())?;
        dict.insert(
            "Kids",
            Object::Array(new_order.iter().map(|&r| Object::Reference(r)).collect()),
        );
        dict.insert("Count", Object::Integer(new_order.len() as i64));
        modified.push((pages_node_ref, before, Object::Dictionary(dict)));
        self.page_tree.as_mut().unwrap().order = new_order;
        Ok(())
    }

    /// Refuse un indice de page hors de l'ordre courant **avant** toute
    /// modification. `ensure_flat_page_tree` active l'arbre aplati sans
    /// encore toucher au catalogue (son `EditOp` n'est validé qu'avec celui de
    /// l'opération) : une opération qui échouait ensuite sur son indice
    /// laissait l'arbre aplati actif mais orphelin, et les opérations de page
    /// suivantes ne réécrivaient plus `/Root /Pages` (perdues à la
    /// sauvegarde).
    fn check_page_index(&self, index: usize) -> Result<(), String> {
        let count = self.page_count()?;
        if index >= count {
            return Err(format!("page index {index} out of bounds (0..{count})"));
        }
        Ok(())
    }

    /// Nombre de pages courant (après d'éventuelles manipulations en
    /// attente dans cette session, avant qu'elles ne soient sauvegardées).
    pub fn page_count(&self) -> Result<usize, String> {
        match &self.page_tree {
            Some(state) => Ok(state.order.len()),
            None => self.doc.page_count().map_err(|e| e.to_string()),
        }
    }

    /// Insère une page blanche (contenu vide, `/Resources` vide) à l'indice
    /// `at_index` (borné à `[0, page_count]`, donc `page_count` insère à la
    /// fin).
    pub fn insert_blank_page(
        &mut self,
        at_index: usize,
        media_box: [f64; 4],
    ) -> Result<(), String> {
        let mut modified = self.ensure_flat_page_tree()?;
        let pages_node_ref = self.page_tree.as_ref().unwrap().pages_node_ref;

        let content_num = self.alloc_num();
        self.pending.insert(
            content_num,
            Object::Stream(Stream {
                dict: Dictionary::new(),
                raw_data: Vec::new(),
            }),
        );

        let page_num = self.alloc_num();
        let page_ref = ObjRef::new(page_num, 0);
        let mut page_dict = Dictionary::new();
        page_dict.insert("Type", Object::Name("Page".to_string()));
        page_dict.insert("Parent", Object::Reference(pages_node_ref));
        page_dict.insert(
            "MediaBox",
            Object::Array(media_box.iter().map(|&n| Object::Real(n)).collect()),
        );
        page_dict.insert("Resources", Object::Dictionary(Dictionary::new()));
        page_dict.insert("Contents", Object::Reference(ObjRef::new(content_num, 0)));
        self.pending.insert(page_num, Object::Dictionary(page_dict));

        let mut new_order = self.page_tree.as_ref().unwrap().order.clone();
        let at_index = at_index.min(new_order.len());
        new_order.insert(at_index, page_ref);
        self.update_page_order(new_order, &mut modified)?;

        self.commit(EditOp::new(modified));
        Ok(())
    }

    /// Insère une nouvelle page à `at_index` dont le seul contenu est
    /// `jpeg_bytes` dessiné en plein cadre (Sprint 15-16, "insertion
    /// d'images") — les octets JPEG sont intégrés **tels quels**
    /// (`/Filter /DCTDecode`), sans redécoder/recompresser : `/Width`,
    /// `/Height` et `/ColorSpace` sont lus depuis les en-têtes JPEG
    /// (`pdf_core::filters::jpeg_dimensions`) sans décoder les pixels.
    /// `/MediaBox` de la nouvelle page correspond aux dimensions de l'image
    /// en points (1 pixel = 1 point, le choix le plus simple qui reste
    /// correct — pas de résolution DPI à interpréter). **Formats non
    /// gérés :** PNG et autres (nécessiteraient soit une réencodage en
    /// JPEG, soit le support d'échantillons bruts `FlateDecode`, hors
    /// périmètre de cette passe).
    pub fn insert_image_page(&mut self, at_index: usize, jpeg_bytes: &[u8]) -> Result<(), String> {
        let (width, height, components) =
            pdf_core::filters::jpeg_dimensions(jpeg_bytes).map_err(|e| e.to_string())?;
        let color_space = match components {
            1 => "DeviceGray",
            4 => "DeviceCMYK",
            _ => "DeviceRGB",
        };

        let mut modified = self.ensure_flat_page_tree()?;
        let pages_node_ref = self.page_tree.as_ref().unwrap().pages_node_ref;

        let image_num = self.alloc_num();
        let mut image_dict = Dictionary::new();
        image_dict.insert("Type", Object::Name("XObject".to_string()));
        image_dict.insert("Subtype", Object::Name("Image".to_string()));
        image_dict.insert("Width", Object::Integer(width as i64));
        image_dict.insert("Height", Object::Integer(height as i64));
        image_dict.insert("ColorSpace", Object::Name(color_space.to_string()));
        image_dict.insert("BitsPerComponent", Object::Integer(8));
        image_dict.insert("Filter", Object::Name("DCTDecode".to_string()));
        self.pending.insert(
            image_num,
            Object::Stream(Stream {
                dict: image_dict,
                raw_data: jpeg_bytes.to_vec(),
            }),
        );

        let content_num = self.alloc_num();
        let content = format!("q {width} 0 0 {height} 0 0 cm /Im0 Do Q");
        self.pending.insert(
            content_num,
            Object::Stream(Stream {
                dict: Dictionary::new(),
                raw_data: content.into_bytes(),
            }),
        );

        let mut xobject_res = Dictionary::new();
        xobject_res.insert("Im0", Object::Reference(ObjRef::new(image_num, 0)));
        let mut resources = Dictionary::new();
        resources.insert("XObject", Object::Dictionary(xobject_res));

        let page_num = self.alloc_num();
        let page_ref = ObjRef::new(page_num, 0);
        let mut page_dict = Dictionary::new();
        page_dict.insert("Type", Object::Name("Page".to_string()));
        page_dict.insert("Parent", Object::Reference(pages_node_ref));
        page_dict.insert(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(width as i64),
                Object::Integer(height as i64),
            ]),
        );
        page_dict.insert("Resources", Object::Dictionary(resources));
        page_dict.insert("Contents", Object::Reference(ObjRef::new(content_num, 0)));
        self.pending.insert(page_num, Object::Dictionary(page_dict));

        let mut new_order = self.page_tree.as_ref().unwrap().order.clone();
        let at_index = at_index.min(new_order.len());
        new_order.insert(at_index, page_ref);
        self.update_page_order(new_order, &mut modified)?;

        self.commit(EditOp::new(modified));
        Ok(())
    }

    /// Supprime la page `index` (juste retirée de `/Kids` — l'objet page
    /// lui-même et son contenu restent alloués, orphelins, voir la doc de
    /// module sur le garbage collection).
    pub fn delete_page(&mut self, index: usize) -> Result<(), String> {
        self.check_page_index(index)?;
        let mut modified = self.ensure_flat_page_tree()?;
        let mut new_order = self.page_tree.as_ref().unwrap().order.clone();
        if index >= new_order.len() {
            return Err(format!(
                "page index {index} out of bounds (0..{})",
                new_order.len()
            ));
        }
        let deleted = new_order.remove(index);
        // Une même page peut figurer deux fois dans l'ordre (la même page
        // source insérée deux fois) : ses références ne pendent alors pas.
        let still_present = new_order.contains(&deleted);
        self.update_page_order(new_order, &mut modified)?;
        if !still_present {
            self.prune_references_to_page(deleted, &mut modified)?;
        }
        self.commit(EditOp::new(modified));
        Ok(())
    }

    /// Déplace la page `from` à la position `to` (les autres pages se
    /// décalent en conséquence, comme `Vec::insert` après un `remove`).
    pub fn move_page(&mut self, from: usize, to: usize) -> Result<(), String> {
        self.check_page_index(from)?;
        self.check_page_index(to)?;
        let mut modified = self.ensure_flat_page_tree()?;
        let mut new_order = self.page_tree.as_ref().unwrap().order.clone();
        if from >= new_order.len() || to >= new_order.len() {
            return Err(format!("page index out of bounds (0..{})", new_order.len()));
        }
        let page_ref = new_order.remove(from);
        new_order.insert(to, page_ref);
        self.update_page_order(new_order, &mut modified)?;
        self.commit(EditOp::new(modified));
        Ok(())
    }

    /// Ajoute `delta` degrés (multiple de 90 attendu, mais pas vérifié) à
    /// `/Rotate` de la page `index`, normalisé dans `[0, 360)`.
    pub fn rotate_page(&mut self, index: usize, delta: i32) -> Result<(), String> {
        self.check_page_index(index)?;
        let mut modified = self.ensure_flat_page_tree()?;
        let page_ref = *self
            .page_tree
            .as_ref()
            .unwrap()
            .order
            .get(index)
            .ok_or_else(|| format!("page index {index} out of bounds"))?;
        let before = self.current(page_ref.num)?;
        let mut dict = before
            .as_dict()
            .cloned()
            .ok_or_else(|| "page object is not a dictionary".to_string())?;
        let current_rotate = dict.get("Rotate").and_then(|o| o.as_int()).unwrap_or(0);
        let new_rotate = (current_rotate + delta as i64).rem_euclid(360);
        dict.insert("Rotate", Object::Integer(new_rotate));
        modified.push((page_ref, before, Object::Dictionary(dict)));
        self.commit(EditOp::new(modified));
        Ok(())
    }

    /// Copie les pages `source_indices` de `source` (document distinct,
    /// potentiellement produit par un tout autre outil) dans cette session,
    /// insérées à `at_index` — Sprint 15-16, "fusion de documents". Copie
    /// **tout** ce que chaque page référence transitivement (ressources,
    /// polices, images, annotations...), renuméroté pour ne jamais entrer
    /// en collision avec les numéros déjà utilisés dans cette session (voir
    /// `copy_object_recursive`).
    pub fn insert_pages_from(
        &mut self,
        source: &Document,
        source_indices: &[usize],
        at_index: usize,
    ) -> Result<(), String> {
        let source_pages = source.pages().map_err(|e| e.to_string())?;
        if let Some(&bad) = source_indices.iter().find(|&&i| i >= source_pages.len()) {
            return Err(format!("source page index {bad} out of bounds"));
        }
        let mut modified = self.ensure_flat_page_tree()?;
        let pages_node_ref = self.page_tree.as_ref().unwrap().pages_node_ref;

        // Pages sources non insérées : `null` (audit 2026-10-26 #8). Le
        // formulaire source n'est pas fusionné, d'où l'élagage du `/Parent`
        // des widgets (voir `CopyRules`).
        let mut inserted = std::collections::HashSet::new();
        for &src_index in source_indices {
            let src_page = source_pages
                .get(src_index)
                .ok_or_else(|| format!("source page index {src_index} out of bounds"))?;
            if let Some(r) = src_page.object_ref {
                inserted.insert(r.num);
            }
        }
        let mut rules = CopyRules::keeping_pages(&source_pages, &inserted, true);

        // Formulaire source restreint aux widgets des pages insérées (audit
        // 2026-10-26 #25) : ces widgets gardent leur `/Parent`, dont la liste
        // `/Kids` est elle-même restreinte, et leurs champs rejoignent
        // `/Fields` (`import_form_fields`). Ils le perdaient tous, et aucun
        // champ n'était ajouté : le formulaire fusionné était inerte.
        let source_form = source
            .root()
            .ok()
            .and_then(|root| root.get("AcroForm").cloned())
            .and_then(|o| source.get(&o).ok())
            .and_then(|o| o.as_dict().cloned());
        let mut form_to_import = None;
        if let Some(acroform) = source_form {
            let widgets = annotation_refs_on_pages(
                source,
                source_indices.iter().filter_map(|&i| source_pages.get(i)),
            )?;
            let (filtered, overrides, decisions) =
                acroform_for_widgets(source, &acroform, &widgets);
            rules.overrides.extend(overrides);
            rules.keep_parent_for = widgets
                .into_iter()
                .filter(|num| decisions.get(num) == Some(&true))
                .collect();
            form_to_import = Some(filtered);
        }

        let mut copy_map = std::collections::HashMap::new();
        let mut new_refs = Vec::with_capacity(source_indices.len());
        for &src_index in source_indices {
            let src_page = &source_pages[src_index];
            let new_ref =
                self.copy_page(source, src_page, pages_node_ref, &mut copy_map, &rules)?;
            new_refs.push(new_ref);
        }

        let mut new_order = self.page_tree.as_ref().unwrap().order.clone();
        let at_index = at_index.min(new_order.len());
        for (offset, r) in new_refs.into_iter().enumerate() {
            new_order.insert(at_index + offset, r);
        }
        self.update_page_order(new_order, &mut modified)?;
        if let Some(fields) = form_to_import {
            self.import_form_fields(source, &fields, &mut copy_map, &rules, &mut modified)?;
        }
        self.commit(EditOp::new(modified));
        Ok(())
    }

    /// Concatène la totalité de `source` à la fin du document courant —
    /// cas d'usage le plus courant de `insert_pages_from`.
    pub fn merge_document(&mut self, source: &Document) -> Result<(), String> {
        let count = source.page_count().map_err(|e| e.to_string())?;
        let indices: Vec<usize> = (0..count).collect();
        let at_index = self.page_count()?;
        self.insert_pages_from(source, &indices, at_index)
    }

    /// Copie une page de `source` (dictionnaire + tout ce qu'il référence
    /// transitivement) dans `self.pending`, avec ses attributs hérités
    /// (`/MediaBox`/`/Rotate`/`/Resources`) cuits en dur comme le fait
    /// `ensure_flat_page_tree` pour les pages déjà présentes.
    fn copy_page(
        &mut self,
        source: &Document,
        src_page: &pdf_core::page::Page,
        pages_node_ref: ObjRef,
        copy_map: &mut std::collections::HashMap<u32, u32>,
        rules: &CopyRules,
    ) -> Result<ObjRef, String> {
        let src_ref = src_page.object_ref.ok_or_else(|| {
            "source page has no indirect object reference (inline in /Kids, not supported)"
                .to_string()
        })?;
        let new_num = *copy_map.entry(src_ref.num).or_insert_with(|| {
            let n = self.next_num;
            self.next_num += 1;
            n
        });

        let raw_page = source.resolve(src_ref).map_err(|e| e.to_string())?;
        let raw_page_dict = raw_page
            .as_dict()
            .ok_or_else(|| "source page is not a dictionary".to_string())?;
        let copied = copy_object_recursive(
            source,
            &Object::Dictionary(strip_page_tree_links(raw_page_dict)),
            &mut self.pending,
            &mut self.next_num,
            copy_map,
            rules,
        )?;
        let mut dict = copied
            .as_dict()
            .cloned()
            .ok_or_else(|| "copied page is not a dictionary".to_string())?;
        if dict.get("CropBox").is_none() {
            if let Some(crop_box) =
                inherited_attribute(raw_page_dict, "CropBox", |o| source.get(o).ok())
            {
                dict.insert("CropBox", crop_box);
            }
        }

        dict.insert("Type", Object::Name("Page".to_string()));
        dict.insert("Parent", Object::Reference(pages_node_ref));
        dict.insert(
            "MediaBox",
            Object::Array(
                src_page
                    .media_box
                    .iter()
                    .map(|&n| Object::Real(n))
                    .collect(),
            ),
        );
        dict.insert("Rotate", Object::Integer(src_page.rotate as i64));
        let copied_resources = copy_object_recursive(
            source,
            &Object::Dictionary(src_page.resources.clone()),
            &mut self.pending,
            &mut self.next_num,
            copy_map,
            rules,
        )?;
        dict.insert("Resources", copied_resources);

        self.pending.insert(new_num, Object::Dictionary(dict));
        Ok(ObjRef::new(new_num, 0))
    }

    /// Sauvegarde incrémentale (Sprint 13-14, `Document::save_incremental`)
    /// vers `path` : ajoute tous les objets en attente au fichier original,
    /// sans jamais le modifier en place.
    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<(), String> {
        pdf_core::write_atomic(path, &self.to_bytes()?).map_err(|e| e.to_string())?;
        self.saved_undo_len = self.undo_stack.len();
        Ok(())
    }

    /// À utiliser **à la place de** `save_as` après un `redact_region` (voir
    /// `ROADMAP_IMPROVEMENT.md` §1.2, étape 4) : une sauvegarde incrémentale
    /// classique ne fait qu'*ajouter* — l'ancien flux de contenu contenant le
    /// texte caviardé reste physiquement présent dans le fichier, juste
    /// superseded dans la xref, et donc récupérable par n'importe quel outil
    /// lisant les révisions antérieures ou scannant les octets bruts. C'est
    /// exactement le piège classique des outils de "caviardage" qui ne font
    /// qu'une sauvegarde incrémentale — inacceptable pour un vrai caviardage.
    ///
    /// Rouvre les octets sauvegardés incrémentalement (`to_bytes`), puis les
    /// réécrit entièrement via `export_redacted` (garbage collector par
    /// reconstruction, ne copie que les objets atteignables depuis les
    /// pages) : l'ancien flux, plus référencé par aucune page, n'est simplement
    /// jamais copié dans la sortie.
    pub fn save_redacted(&mut self, path: impl AsRef<Path>) -> Result<(), String> {
        let incremental = self.to_bytes()?;
        let reopened = Document::open(incremental).map_err(|e| e.to_string())?;
        let optimized = export_redacted(&reopened)?;
        pdf_core::write_atomic(path, &optimized).map_err(|e| e.to_string())?;
        self.saved_undo_len = self.undo_stack.len();
        Ok(())
    }

    /// Comme `save_as`, mais renvoie les octets plutôt que de les écrire sur
    /// disque — utilisé par `pdf-app::Session` (viewer) pour obtenir un
    /// aperçu à jour des modifications en attente : les rouvrir dans un
    /// `Document` en lecture pour le rendu, sans passer par un fichier
    /// temporaire ni toucher au fichier réellement ouvert par l'utilisateur.
    ///
    /// Refuse d'écrire des modifications dans un document chiffré. Audit
    /// 2026-10-26 #9 : la garde existait seulement dans `pdf-app`, et
    /// `pdf-cli highlight encrypted.pdf out.pdf …` écrivait sans erreur des
    /// objets en clair dans un fichier dont `/Encrypt` s'applique à tous les
    /// objets, donc un document corrompu. La garde est placée à l'écriture,
    /// seul point où la corruption se produit, et non à l'ouverture :
    /// `pdf-app` crée une `EditSession` pour tout document, chiffré compris,
    /// et doit pouvoir l'afficher et l'imprimer.
    ///
    /// Sans modification en attente, les octets d'origine sont renvoyés tels
    /// quels. `save_incremental` ajoutait sinon une section de mise à jour
    /// vide dont le trailer ne reprend pas `/Encrypt` : sur un PDF chiffré,
    /// ce dernier trailer faisait du fichier un document non chiffré aux
    /// contenus illisibles. Imprimer un PDF chiffré sans l'avoir modifié
    /// (`pdf-app::Session::current_bytes`) envoyait ainsi à Aperçu un fichier
    /// cassé.
    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        if self.pending.is_empty() {
            return Ok(self.doc.raw_bytes().to_vec());
        }
        if self.doc.is_encrypted() {
            return Err(
                "l'édition d'un PDF chiffré n'est pas encore prise en charge ; exportez d'abord une \
                 copie déchiffrée"
                    .to_string(),
            );
        }
        let objects: Vec<(ObjRef, Object)> = self
            .pending
            .iter()
            .map(|(&num, obj)| {
                let gen = self.generations.get(&num).copied().unwrap_or(0);
                (ObjRef::new(num, gen), obj.clone())
            })
            .collect();
        self.doc
            .save_incremental(&objects)
            .map_err(|e| e.to_string())
    }
}

/// Profondeur maximale de la chaîne `/Parent` remontée par
/// `inherited_attribute` : un arbre de pages réel en a quelques niveaux.
const MAX_PAGE_TREE_DEPTH: usize = 64;

/// Valeur de l'attribut héritable `key` (ISO 32000-1 §7.7.3.4) que
/// `page_dict`, qui ne le porte pas lui-même, reçoit du premier de ses
/// ancêtres `/Parent` qui le définit — valeur résolue par `resolve`, qui
/// suit une référence et renvoie toute autre valeur telle quelle.
///
/// Audit 2026-10-26 #23 : `/MediaBox`, `/Rotate` et `/Resources` étaient
/// recopiés sur la page quand son `/Parent` change (aplatissement de l'arbre,
/// fusion, extraction, export), pas `/CropBox`. Une page qui héritait sa zone
/// de recadrage s'affichait alors en entier, traits de coupe compris. La
/// remontée est bornée (`MAX_PAGE_TREE_DEPTH`), ce qui arrête aussi un cycle.
/// Seul un tableau de nombres est retenu : toute autre valeur est invalide
/// pour les boîtes, seul usage de cette fonction, et la valeur peut ainsi
/// être recopiée telle quelle dans un autre document.
fn inherited_attribute(
    page_dict: &Dictionary,
    key: &str,
    resolve: impl Fn(&Object) -> Option<Object>,
) -> Option<Object> {
    let mut parent = page_dict.get("Parent").cloned();
    for _ in 0..MAX_PAGE_TREE_DEPTH {
        let node = resolve(parent.as_ref()?)?;
        let node = node.as_dict()?;
        if let Some(value) = node.get(key) {
            return resolve(value).filter(|v| {
                v.as_array().is_some_and(|items| {
                    items
                        .iter()
                        .all(|n| matches!(n, Object::Integer(_) | Object::Real(_)))
                })
            });
        }
        parent = node.get("Parent").cloned();
    }
    None
}

/// Retire du dictionnaire de page brut résolu (`Document::resolve`, avant
/// tout traitement) les clés qui remontent vers l'arbre de pages du document
/// source plutôt que vers du contenu propre à cette page : `/Parent` (nœud
/// `/Pages` parent -> `/Kids` -> **toutes** les pages du document, voir
/// AUDIT_FIXES_2026-09-03.md #5), `/StructParents` (index dans
/// `/StructTreeRoot`, propre au document source) et `/B` (billboard beads,
/// liste chaînée d'autres pages). Doit être appelé **avant**
/// `copy_object_recursive` sur le dictionnaire de page — après, la fuite a
/// déjà eu lieu.
fn strip_page_tree_links(dict: &Dictionary) -> Dictionary {
    let mut out = dict.clone();
    out.remove("Parent");
    out.remove("StructParents");
    out.remove("B");
    out
}

fn num(o: &Object) -> f64 {
    match o {
        Object::Integer(n) => *n as f64,
        Object::Real(f) => *f,
        _ => 0.0,
    }
}

/// Corps (sans les parenthèses) de la chaîne littérale qui dessine `text`
/// avec la police `/Helv` des apparences générées ici, déclarée en
/// `WinAnsiEncoding` (voir `alloc_helvetica_font`) — ISO 32000-1 §7.3.4.2
/// et annexe D.2.
///
/// Audit 2026-10-26 #22 : le texte était recopié en UTF-8 (« été » devenait
/// les octets `C3 A9 74 C3 A9`), que tout lecteur, notre rendu compris,
/// affiche « Ã©tÃ© » à travers WinAnsi. Chaque caractère est désormais
/// converti en son code WinAnsi (cp1252) ; un caractère absent de cette
/// table devient `?`. `\`, `(` et `)` sont échappés, et les octets de
/// contrôle écrits en octal pour qu'aucun saut de ligne ne soit normalisé
/// par un lecteur.
fn winansi_literal(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for c in text.chars() {
        let byte = winansi_byte(c).unwrap_or(b'?');
        match byte {
            b'\\' | b'(' | b')' => {
                out.push(b'\\');
                out.push(byte);
            }
            0x00..=0x1F | 0x7F => out.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
            _ => out.push(byte),
        }
    }
    out
}

/// Code WinAnsi (cp1252, ISO 32000-1 annexe D.2) de `c`, s'il en a un.
fn winansi_byte(c: char) -> Option<u8> {
    let code = c as u32;
    match code {
        0x00..=0x7F | 0xA0..=0xFF => Some(code as u8),
        _ => {
            // Plage 0x80-0x9F : les caractères que cp1252 y place à la place
            // des contrôles C1 de Latin-1.
            const HIGH: [(char, u8); 27] = [
                ('€', 0x80),
                ('‚', 0x82),
                ('ƒ', 0x83),
                ('„', 0x84),
                ('…', 0x85),
                ('†', 0x86),
                ('‡', 0x87),
                ('ˆ', 0x88),
                ('‰', 0x89),
                ('Š', 0x8A),
                ('‹', 0x8B),
                ('Œ', 0x8C),
                ('Ž', 0x8E),
                ('‘', 0x91),
                ('’', 0x92),
                ('“', 0x93),
                ('”', 0x94),
                ('•', 0x95),
                ('–', 0x96),
                ('—', 0x97),
                ('˜', 0x98),
                ('™', 0x99),
                ('š', 0x9A),
                ('›', 0x9B),
                ('œ', 0x9C),
                ('ž', 0x9E),
                ('Ÿ', 0x9F),
            ];
            HIGH.iter().find(|&&(ch, _)| ch == c).map(|&(_, b)| b)
        }
    }
}

/// Encode `text` en chaîne de texte PDF (ISO 32000-1 §7.9.2.2), pour
/// `/Contents`, `/V` et toute autre entrée lue comme du texte par un lecteur.
///
/// Audit 2026-10-26 #22 : ces entrées recevaient les octets UTF-8 bruts, que
/// les lecteurs décodent en PDFDocEncoding (« été » → « Ã©tÃ© »). Un texte
/// entièrement ASCII est écrit tel quel (PDFDocEncoding et ASCII coïncident
/// sur cette plage) ; tout autre texte l'est en UTF-16BE précédé du BOM
/// `FE FF`. Les caractères Latin-1 ne sont pas écrits en PDFDocEncoding :
/// `pdf_core::Object::as_text_string` lit une chaîne sans BOM comme de
/// l'UTF-8, si bien que la valeur relue par ce moteur serait altérée.
fn encode_text_string(text: &str) -> Vec<u8> {
    if text.is_ascii() {
        return text.as_bytes().to_vec();
    }
    let mut out = vec![0xFE, 0xFF];
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_be_bytes());
    }
    out
}

/// Copie récursivement `obj` (potentiellement lui-même une référence, ou
/// contenant des références imbriquées à n'importe quelle profondeur) de
/// `source` vers `pending`, en renumérotant tout objet indirect rencontré
/// via un compteur partagé `next_num` — Sprint 15-16, cœur de la fusion de
/// documents (`EditSession::insert_pages_from`) et du découpage
/// (`extract_pages`).
///
/// `copy_map` (ancien numéro dans `source` -> nouveau numéro) sert deux
/// rôles à la fois : ne copier qu'une seule fois un objet partagé
/// référencé plusieurs fois (ex. une police utilisée par toutes les pages),
/// et casser les cycles (le nouveau numéro est réservé **avant** de
/// résoudre/copier récursivement l'objet référencé, donc une référence
/// arrière retrouve un numéro déjà attribué plutôt que de boucler à
/// l'infini).
///
/// Itératif sur les références (audit 2026-10-26 #26) : suivre chaque
/// `N 0 R` par un appel récursif faisait déborder la pile sur une chaîne
/// `1 0 R → 2 0 R → …` de quelques dizaines de milliers de maillons (fusion
/// ou extraction d'un document hostile). Une référence rencontrée reçoit
/// son nouveau numéro tout de suite (même rôle de `copy_map` qu'avant) mais
/// est mise en file au lieu d'être suivie ; la récursion ne descend donc
/// plus qu'à l'intérieur d'un seul objet (tableaux et dictionnaires
/// imbriqués), dont la profondeur est déjà bornée par le parseur. Aucune
/// limite arbitraire n'est imposée à la longueur d'une chaîne légitime.
fn copy_object_recursive(
    source: &Document,
    obj: &Object,
    pending: &mut std::collections::BTreeMap<u32, Object>,
    next_num: &mut u32,
    copy_map: &mut std::collections::HashMap<u32, u32>,
    rules: &CopyRules,
) -> Result<Object, String> {
    let mut queue: Vec<(ObjRef, u32)> = Vec::new();
    let out = copy_object_shallow(obj, None, next_num, copy_map, &mut queue, rules)?;
    while let Some((old_ref, new_num)) = queue.pop() {
        let resolved = match rules.overrides.get(&old_ref.num) {
            Some(replacement) => replacement.clone(),
            None => source.resolve(old_ref).map_err(|e| e.to_string())?,
        };
        // Un nœud `/Pages` source n'est jamais recopié, quelle que soit la
        // façon dont on l'atteint : son `/Kids` mènerait à toutes les pages.
        // La copie construit toujours son propre arbre de pages.
        let copied = if is_page_tree_node(&resolved, "Pages") {
            Object::Null
        } else {
            copy_object_shallow(
                &resolved,
                Some(old_ref.num),
                next_num,
                copy_map,
                &mut queue,
                rules,
            )?
        };
        pending.insert(new_num, copied);
    }
    Ok(out)
}

/// Règles d'une copie d'objets depuis un document source (voir
/// `copy_object_recursive`).
#[derive(Default)]
struct CopyRules {
    /// Objets sources remplacés par une autre valeur avant d'être copiés.
    /// Sert à faire pointer vers `null` toute page source qui ne fait pas
    /// partie de la copie (audit 2026-10-26 #8), et à substituer des champs
    /// de formulaire filtrés lors d'une sauvegarde caviardée (#7).
    overrides: HashMap<u32, Object>,
    /// Élaguer `/Parent` des dictionnaires d'annotation ou de XObject (ceux
    /// qui portent `/Subtype`). Indispensable quand seule une partie des
    /// pages est copiée : le `/Parent` d'un widget remonte au champ AcroForm,
    /// dont `/Kids` mène aux widgets d'autres pages
    /// (AUDIT_FIXES_2026-09-03.md #5). Nuisible quand toutes les pages sont
    /// copiées : le formulaire conservé y perdrait le lien de ses widgets
    /// vers leurs champs.
    skip_annotation_parent: bool,
    /// Objets sources dont le `/Parent` est suivi malgré
    /// `skip_annotation_parent` : les widgets d'un champ que la copie reprend
    /// (fusion de pages, audit 2026-10-26 #25).
    keep_parent_for: std::collections::HashSet<u32>,
}

impl CopyRules {
    /// Règles d'une copie qui ne garde que les pages `kept` de `source` :
    /// toute autre page source devient `null`.
    fn keeping_pages(
        source_pages: &[pdf_core::page::Page],
        kept: &std::collections::HashSet<u32>,
        skip_annotation_parent: bool,
    ) -> Self {
        let overrides = source_pages
            .iter()
            .filter_map(|page| page.object_ref)
            .filter(|r| !kept.contains(&r.num))
            .map(|r| (r.num, Object::Null))
            .collect();
        Self {
            overrides,
            skip_annotation_parent,
            keep_parent_for: std::collections::HashSet::new(),
        }
    }
}

/// Vrai si `obj` est un dictionnaire dont `/Type` vaut `type_name`.
fn is_page_tree_node(obj: &Object, type_name: &str) -> bool {
    obj.as_dict()
        .and_then(|d| d.get("Type"))
        .and_then(|t| t.as_name())
        == Some(type_name)
}

/// Copie `obj` sans suivre ses références : chacune est renumérotée (ou
/// retrouvée dans `copy_map`) et, si elle est nouvelle, ajoutée à `queue`
/// pour que `copy_object_recursive` la copie à son tour. `self_num` est le
/// numéro de l'objet source copié quand `obj` en est la valeur entière (voir
/// `CopyRules::keep_parent_for`), `None` pour une valeur imbriquée.
fn copy_object_shallow(
    obj: &Object,
    self_num: Option<u32>,
    next_num: &mut u32,
    copy_map: &mut std::collections::HashMap<u32, u32>,
    queue: &mut Vec<(ObjRef, u32)>,
    rules: &CopyRules,
) -> Result<Object, String> {
    match obj {
        Object::Reference(r) => {
            if let Some(&new_num) = copy_map.get(&r.num) {
                return Ok(Object::Reference(ObjRef::new(new_num, 0)));
            }
            let new_num = *next_num;
            *next_num += 1;
            copy_map.insert(r.num, new_num);
            queue.push((*r, new_num));
            Ok(Object::Reference(ObjRef::new(new_num, 0)))
        }
        Object::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(copy_object_shallow(
                    item, None, next_num, copy_map, queue, rules,
                )?);
            }
            Ok(Object::Array(out))
        }
        Object::Dictionary(dict) => {
            // Le `/Parent` d'une page ou d'un nœud `/Pages` remonte vers
            // l'arbre de pages source, donc vers **toutes** ses pages : il
            // n'est jamais suivi. Audit 2026-10-26 #8 : seul le `/Parent` des
            // dictionnaires à `/Subtype` était élagué. Une annotation `/Link`
            // dont `/Dest` vise une page menait à cette page, puis par son
            // `/Parent` à tout l'arbre : extraire une seule page embarquait
            // le contenu des autres. Celui d'une annotation ou d'un XObject
            // dépend du type de copie (voir `CopyRules`).
            let skip_parent = matches!(
                dict.get("Type").and_then(|t| t.as_name()),
                Some("Page") | Some("Pages")
            ) || (rules.skip_annotation_parent
                && dict.get("Subtype").is_some()
                && !self_num.is_some_and(|n| rules.keep_parent_for.contains(&n)));
            let mut out = Dictionary::new();
            for (k, v) in dict.iter() {
                if skip_parent && k.as_str() == "Parent" {
                    continue;
                }
                out.insert(
                    k.clone(),
                    copy_object_shallow(v, None, next_num, copy_map, queue, rules)?,
                );
            }
            Ok(Object::Dictionary(out))
        }
        Object::Stream(stream) => {
            let mut out_dict = Dictionary::new();
            for (k, v) in stream.dict.iter() {
                out_dict.insert(
                    k.clone(),
                    copy_object_shallow(v, None, next_num, copy_map, queue, rules)?,
                );
            }
            // Les octets bruts ne sont jamais redécodés/recompressés : le
            // `/Filter` copié ci-dessus (une simple valeur `/Name`/`Array`,
            // sans référence à réécrire) reste cohérent avec eux tels quels.
            Ok(Object::Stream(Stream {
                dict: out_dict,
                raw_data: stream.raw_data.clone(),
            }))
        }
        other => Ok(other.clone()),
    }
}

/// Ce qu'une reconstruction de document (`rebuild_document`) reprend du
/// catalogue et du trailer source. Audit 2026-10-26 #7 : les trois usages
/// passaient par le même catalogue minimal (`/Type` + `/Pages`) et un trailer
/// réduit à `/Size` + `/Root`. Exporter ou sauvegarder après un caviardage
/// perdait ainsi le formulaire (devenu inerte), les signets, les destinations
/// nommées, l'étiquetage des pages, l'action d'ouverture, l'arbre de
/// structure (accessibilité), les métadonnées, `/Info` et `/ID`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rebuild {
    /// Sous-ensemble de pages (`extract_pages`) : catalogue minimal, comme
    /// avant. Signets, formulaire, étiquettes de pages, arbre de structure et
    /// destinations nommées décrivent le document *entier* : ils pointeraient
    /// vers des pages absentes, ou en révéleraient le contenu (titres de
    /// signets, valeurs de champs).
    Subset,
    /// Document entier (`export_optimized`) : tout le catalogue est repris,
    /// sauf `/Pages` qui est reconstruit, ainsi que `/Info` et `/ID`.
    WholeDocument,
    /// Document entier après caviardage (`save_redacted`, `export_redacted`) :
    /// comme `WholeDocument`, sans ce qui peut conserver le texte caviardé
    /// hors du flux de contenu. Sont retirés les métadonnées XMP et `/Info`
    /// (titre, sujet, mots-clés), l'arbre de structure (`/ActualText`, `/Alt`
    /// des éléments balisés), les données privées d'application
    /// (`/PieceInfo`, où Illustrator garde une copie éditable de la page) et
    /// le formulaire XFA (copie XML des valeurs). `/AcroForm` ne garde que
    /// les champs encore reliés à un widget présent sur une page : un widget
    /// retiré par le caviardage emportait sa vue, mais la valeur `/V` de son
    /// champ restait listée dans `/Fields`.
    Redacted,
}

/// Clés du catalogue source jamais reprises par `rebuild_document`, selon le
/// mode (`/Pages` est toujours reconstruit, `/AcroForm` est filtré à part).
fn catalog_keys_dropped(mode: Rebuild) -> &'static [&'static str] {
    match mode {
        Rebuild::Subset => &[],
        Rebuild::WholeDocument => &["Type", "Pages"],
        Rebuild::Redacted => &[
            "Type",
            "Pages",
            "AcroForm",
            "Metadata",
            "StructTreeRoot",
            "MarkInfo",
            "PieceInfo",
        ],
    }
}

/// Découpage de document (Sprint 15-16, "split") : construit un PDF
/// autonome (`pdf_core::writer::write_standalone`) ne contenant que les
/// pages `indices` de `source` et tout ce qu'elles référencent
/// transitivement — puisque rien d'autre n'est copié, ce fichier ne
/// contient par construction aucun objet inatteignable : un sous-produit
/// naturel de garbage collection, pas une passe séparée. Voir
/// `Rebuild::Subset` pour ce que le catalogue reprend.
pub fn extract_pages(source: &Document, indices: &[usize]) -> Result<Vec<u8>, String> {
    rebuild_document(source, indices, Rebuild::Subset)
}

/// "Export / optimisation" (Sprint 15-16) : réécrit `source` en entier
/// plutôt que de la modifier en place — une sauvegarde incrémentale ne peut
/// qu'ajouter, donc ne peut jamais "faire le ménage" ; reconstruire le
/// fichier à partir des seuls objets atteignables en fait un vrai garbage
/// collector, au prix d'une réécriture complète plutôt qu'un simple ajout.
/// Le catalogue est repris en entier (`Rebuild::WholeDocument`).
/// **Non fait :** linéarisation (réordonnancement des objets pour
/// l'affichage progressif/streaming) — hors périmètre de cette passe, un
/// chantier à part entière.
pub fn export_optimized(source: &Document) -> Result<Vec<u8>, String> {
    let count = source.page_count().map_err(|e| e.to_string())?;
    let indices: Vec<usize> = (0..count).collect();
    rebuild_document(source, &indices, Rebuild::WholeDocument)
}

/// Comme `export_optimized`, pour un document qui a été caviardé : voir
/// `Rebuild::Redacted` pour ce qui n'est pas repris. À utiliser pour tout
/// export complet d'un document caviardé, sans quoi le texte retiré du flux
/// de contenu pourrait ressortir par le catalogue.
pub fn export_redacted(source: &Document) -> Result<Vec<u8>, String> {
    let count = source.page_count().map_err(|e| e.to_string())?;
    let indices: Vec<usize> = (0..count).collect();
    rebuild_document(source, &indices, Rebuild::Redacted)
}

fn rebuild_document(
    source: &Document,
    indices: &[usize],
    mode: Rebuild,
) -> Result<Vec<u8>, String> {
    let mut pending: std::collections::BTreeMap<u32, Object> = std::collections::BTreeMap::new();
    let mut next_num: u32 = 1;
    let mut copy_map: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();

    let pages_node_num = next_num;
    next_num += 1;
    let pages_node_ref = ObjRef::new(pages_node_num, 0);

    let source_pages = source.pages().map_err(|e| e.to_string())?;
    let mut kept_pages = std::collections::HashSet::new();
    for &idx in indices {
        let page = source_pages
            .get(idx)
            .ok_or_else(|| format!("page index {idx} out of bounds"))?;
        if let Some(r) = page.object_ref {
            kept_pages.insert(r.num);
        }
    }
    let mut rules = CopyRules::keeping_pages(&source_pages, &kept_pages, mode == Rebuild::Subset);

    let source_root = source
        .trailer()
        .get("Root")
        .map(|root| source.get(root))
        .transpose()
        .map_err(|e| e.to_string())?
        .and_then(|root| root.as_dict().cloned())
        .unwrap_or_else(Dictionary::new);

    // Formulaire filtré calculé *avant* la copie des pages : les widgets
    // conservés y retrouvent leur champ par `/Parent`, et un champ dont la
    // liste `/Kids` change doit déjà être substitué à ce moment-là.
    let redacted_acroform = match (mode, source_root.get("AcroForm")) {
        (Rebuild::Redacted, Some(acroform)) => {
            let acroform = source
                .get(acroform)
                .map_err(|e| e.to_string())?
                .as_dict()
                .cloned();
            match acroform {
                Some(acroform) => {
                    let widgets = annotation_refs_on_pages(source, &source_pages)?;
                    let (filtered, field_overrides, _) =
                        acroform_for_widgets(source, &acroform, &widgets);
                    rules.overrides.extend(field_overrides);
                    Some(filtered)
                }
                None => None,
            }
        }
        _ => None,
    };

    let mut kids = Vec::with_capacity(indices.len());
    for &idx in indices {
        let src_page = &source_pages[idx];
        let src_ref = src_page
            .object_ref
            .ok_or_else(|| "source page has no indirect object reference".to_string())?;
        let new_num = *copy_map.entry(src_ref.num).or_insert_with(|| {
            let n = next_num;
            next_num += 1;
            n
        });

        let raw = source.resolve(src_ref).map_err(|e| e.to_string())?;
        let raw_dict = raw
            .as_dict()
            .ok_or_else(|| "source page is not a dictionary".to_string())?;
        let page_dict = match mode {
            Rebuild::Subset => strip_page_tree_links(raw_dict),
            Rebuild::WholeDocument => {
                let mut dict = raw_dict.clone();
                dict.remove("Parent");
                dict
            }
            Rebuild::Redacted => {
                let mut dict = raw_dict.clone();
                // `/StructParents` indexe l'arbre de structure, non repris ;
                // `/PieceInfo` et `/Metadata` de page : voir `Rebuild::Redacted`.
                for key in ["Parent", "StructParents", "PieceInfo", "Metadata"] {
                    dict.remove(key);
                }
                dict
            }
        };
        let copied = copy_object_recursive(
            source,
            &Object::Dictionary(page_dict),
            &mut pending,
            &mut next_num,
            &mut copy_map,
            &rules,
        )?;
        let mut dict = copied
            .as_dict()
            .cloned()
            .ok_or_else(|| "copied page is not a dictionary".to_string())?;
        if dict.get("CropBox").is_none() {
            if let Some(crop_box) = inherited_attribute(raw_dict, "CropBox", |o| source.get(o).ok())
            {
                dict.insert("CropBox", crop_box);
            }
        }
        dict.insert("Type", Object::Name("Page".to_string()));
        dict.insert("Parent", Object::Reference(pages_node_ref));
        dict.insert(
            "MediaBox",
            Object::Array(
                src_page
                    .media_box
                    .iter()
                    .map(|&n| Object::Real(n))
                    .collect(),
            ),
        );
        dict.insert("Rotate", Object::Integer(src_page.rotate as i64));
        let copied_resources = copy_object_recursive(
            source,
            &Object::Dictionary(src_page.resources.clone()),
            &mut pending,
            &mut next_num,
            &mut copy_map,
            &rules,
        )?;
        dict.insert("Resources", copied_resources);

        pending.insert(new_num, Object::Dictionary(dict));
        kids.push(Object::Reference(ObjRef::new(new_num, 0)));
    }

    let mut pages_dict = Dictionary::new();
    pages_dict.insert("Type", Object::Name("Pages".to_string()));
    let kids_len = kids.len();
    pages_dict.insert("Kids", Object::Array(kids));
    pages_dict.insert("Count", Object::Integer(kids_len as i64));
    pending.insert(pages_node_num, Object::Dictionary(pages_dict));

    // Catalogue : copié *après* les pages, pour que signets, destinations et
    // action d'ouverture retrouvent dans `copy_map` les pages déjà copiées.
    let mut root_dict = Dictionary::new();
    root_dict.insert("Type", Object::Name("Catalog".to_string()));
    root_dict.insert("Pages", Object::Reference(pages_node_ref));
    if mode != Rebuild::Subset {
        let dropped = catalog_keys_dropped(mode);
        for (key, value) in source_root.iter() {
            if dropped.contains(&key.as_str()) {
                continue;
            }
            let copied = copy_object_recursive(
                source,
                value,
                &mut pending,
                &mut next_num,
                &mut copy_map,
                &rules,
            )?;
            root_dict.insert(key.clone(), copied);
        }
        if let Some(acroform) = redacted_acroform {
            let copied = copy_object_recursive(
                source,
                &Object::Dictionary(acroform),
                &mut pending,
                &mut next_num,
                &mut copy_map,
                &rules,
            )?;
            root_dict.insert("AcroForm", copied);
        }
    }

    let mut extra_trailer = Dictionary::new();
    if mode != Rebuild::Subset {
        if let Some(id) = source.trailer().get("ID") {
            extra_trailer.insert("ID", id.clone());
        }
    }
    if mode == Rebuild::WholeDocument {
        if let Some(info) = source.trailer().get("Info") {
            let copied = copy_object_recursive(
                source,
                info,
                &mut pending,
                &mut next_num,
                &mut copy_map,
                &rules,
            )?;
            extra_trailer.insert("Info", copied);
        }
    }

    let root_num = next_num;
    pending.insert(root_num, Object::Dictionary(root_dict));

    let objects: Vec<(ObjRef, Object)> = pending
        .into_iter()
        .map(|(n, o)| (ObjRef::new(n, 0), o))
        .collect();
    Ok(pdf_core::writer::write_standalone(
        &objects,
        ObjRef::new(root_num, 0),
        &extra_trailer,
    ))
}

/// Numéros d'objet de toutes les annotations listées dans `/Annots` des
/// pages `pages` de `source`.
fn annotation_refs_on_pages<'a>(
    source: &Document,
    pages: impl IntoIterator<Item = &'a pdf_core::page::Page>,
) -> Result<std::collections::HashSet<u32>, String> {
    let mut refs = std::collections::HashSet::new();
    for page in pages {
        let Some(annots) = page.dict.get("Annots") else {
            continue;
        };
        let annots = source.get(annots).map_err(|e| e.to_string())?;
        if let Some(items) = annots.as_array() {
            refs.extend(items.iter().filter_map(|o| o.as_reference()).map(|r| r.num));
        }
    }
    Ok(refs)
}

/// Profondeur maximale d'un arbre de champs AcroForm parcouru par
/// `acroform_for_widgets` ou `EditSession::prune_field` : un arbre réel en a
/// quelques niveaux ; au-delà (arbre forgé), le parcours s'arrête.
const MAX_FIELD_TREE_DEPTH: usize = 32;

/// Nombre maximal de signets visités par
/// `EditSession::prune_references_to_page` : borne le parcours d'un arbre
/// `/Outlines` forgé (chaînes `/Next` interminables).
const MAX_OUTLINE_ITEMS: usize = 100_000;

/// `/AcroForm` restreint aux widgets `widgets` : `/Fields` et `/CO` ne gardent
/// que les champs reliés à l'un d'eux, et `/XFA` est retiré. Sert à la
/// sauvegarde caviardée (voir `Rebuild::Redacted`, `widgets` étant ceux encore
/// présents sur une page) et à la fusion de pages (`insert_pages_from`,
/// `widgets` étant ceux des pages copiées). Renvoie aussi les champs
/// intermédiaires à substituer pendant la copie, dont la liste `/Kids` perd
/// des enfants, et la décision prise pour chaque champ ou widget visité.
///
/// Un champ sans aucun widget (champ masqué ou calculé, sans `/Kids` et qui
/// n'est pas lui-même un widget) n'est attaché à aucune page : il est
/// conservé.
#[allow(clippy::type_complexity)]
fn acroform_for_widgets(
    source: &Document,
    acroform: &Dictionary,
    widgets: &std::collections::HashSet<u32>,
) -> (Dictionary, HashMap<u32, Object>, HashMap<u32, bool>) {
    let mut decisions: HashMap<u32, bool> = HashMap::new();
    let mut overrides: HashMap<u32, Object> = HashMap::new();

    let mut filtered = acroform.clone();
    filtered.remove("XFA");
    for key in ["Fields", "CO"] {
        let Some(list) = acroform.get(key) else {
            continue;
        };
        let list = source
            .get(list)
            .ok()
            .and_then(|o| o.as_array().map(<[Object]>::to_vec));
        let kept: Vec<Object> = list
            .unwrap_or_default()
            .into_iter()
            .filter(|item| {
                item.as_reference().is_some_and(|r| {
                    keep_field(source, r, widgets, &mut decisions, &mut overrides, 0)
                })
            })
            .collect();
        filtered.insert(key, Object::Array(kept));
    }
    (filtered, overrides, decisions)
}

/// Le champ `field` est-il relié à l'un des widgets retenus ? Voir
/// `acroform_for_widgets`. Mémoïsé dans `decisions`, qui sert aussi de
/// garde contre les cycles (décision provisoire `false` pendant le parcours).
fn keep_field(
    source: &Document,
    field: ObjRef,
    widgets: &std::collections::HashSet<u32>,
    decisions: &mut HashMap<u32, bool>,
    overrides: &mut HashMap<u32, Object>,
    depth: usize,
) -> bool {
    if let Some(&decided) = decisions.get(&field.num) {
        return decided;
    }
    decisions.insert(field.num, false);
    if depth > MAX_FIELD_TREE_DEPTH {
        return false;
    }
    let Some(dict) = source
        .resolve(field)
        .ok()
        .and_then(|o| o.as_dict().cloned())
    else {
        return false;
    };

    let keep = if dict.get("Subtype").and_then(|s| s.as_name()) == Some("Widget") {
        // Widget (enfant d'un champ, ou champ et widget fusionnés).
        widgets.contains(&field.num)
    } else {
        match dict.get("Kids") {
            None => true,
            Some(kids) => {
                let kids = source
                    .get(kids)
                    .ok()
                    .and_then(|o| o.as_array().map(<[Object]>::to_vec))
                    .unwrap_or_default();
                let kept: Vec<Object> = kids
                    .iter()
                    .filter(|kid| {
                        kid.as_reference().is_some_and(|r| {
                            keep_field(source, r, widgets, decisions, overrides, depth + 1)
                        })
                    })
                    .cloned()
                    .collect();
                if kept.len() != kids.len() {
                    let mut updated = dict.clone();
                    updated.insert("Kids", Object::Array(kept.clone()));
                    overrides.insert(field.num, Object::Dictionary(updated));
                }
                !kept.is_empty()
            }
        }
    };
    decisions.insert(field.num, keep);
    keep
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdf_core::interp::Interpreter;

    fn write_fixture(bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "pdf_edit_test_{}_{:p}.pdf",
            std::process::id(),
            bytes
        ));
        std::fs::write(&path, bytes).unwrap();
        path
    }

    /// Bout en bout : ajouter un surlignage, sauvegarder incrémentalement,
    /// rouvrir le fichier obtenu et vérifier qu'il se rend réellement (pas
    /// seulement que la structure `/Annots` existe).
    #[test]
    fn add_highlight_persists_and_renders_after_reopen() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session
            .add_highlight_annotation(0, [100.0, 600.0, 300.0, 630.0], (1.0, 1.0, 0.0), vec![])
            .unwrap();

        let out_path = write_fixture(b"placeholder-for-unique-name");
        session.save_as(&out_path).unwrap();

        let reopened_bytes = std::fs::read(&out_path).unwrap();
        let doc = pdf_core::Document::open(reopened_bytes).unwrap();
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display = Interpreter::run_page_with_annotations(&doc, &page, &content).unwrap();

        let has_yellow_fill = display.items.iter().any(|item| {
            matches!(
                item,
                pdf_core::display::DisplayItem::Path {
                    fill_color: pdf_core::display::Color::Rgb(r, g, b),
                    ..
                } if (*r - 1.0).abs() < 0.01 && (*g - 1.0).abs() < 0.01 && *b < 0.01
            )
        });
        assert!(
            has_yellow_fill,
            "expected the highlight's yellow fill to survive save+reopen, got: {:?}",
            display.items
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// Symétrique de `add_highlight_persists_and_renders_after_reopen`, pour
    /// `/Underline` et `/StrikeOut` (Sprint 20) : une ligne tracée (pas
    /// remplie) doit survivre à la sauvegarde+réouverture.
    #[test]
    fn add_underline_and_strikeout_persist_and_render_as_stroked_lines() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session
            .add_underline_annotation(0, [100.0, 600.0, 300.0, 630.0], (1.0, 0.0, 0.0))
            .unwrap();
        session
            .add_strikeout_annotation(0, [100.0, 500.0, 300.0, 530.0], (0.0, 0.0, 1.0))
            .unwrap();

        let out_path = write_fixture(b"placeholder-for-unique-name-underline");
        session.save_as(&out_path).unwrap();

        let reopened_bytes = std::fs::read(&out_path).unwrap();
        let doc = pdf_core::Document::open(reopened_bytes).unwrap();
        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display = Interpreter::run_page_with_annotations(&doc, &page, &content).unwrap();

        let has_stroked_line = |r: f64, g: f64, b: f64| {
            display.items.iter().any(|item| {
                matches!(
                    item,
                    pdf_core::display::DisplayItem::Path {
                        paint: pdf_core::display::PaintOp::Stroke,
                        stroke_color: pdf_core::display::Color::Rgb(cr, cg, cb),
                        ..
                    } if (*cr - r).abs() < 0.01 && (*cg - g).abs() < 0.01 && (*cb - b).abs() < 0.01
                )
            })
        };
        assert!(
            has_stroked_line(1.0, 0.0, 0.0),
            "expected a red stroked line for the underline, got: {:?}",
            display.items
        );
        assert!(
            has_stroked_line(0.0, 0.0, 1.0),
            "expected a blue stroked line for the strikeout, got: {:?}",
            display.items
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// Undo doit retirer l'annotation de `/Annots` (elle redevient
    /// invisible), redo doit la faire réapparaître — sans jamais retoucher
    /// le fichier sur disque (`EditSession` ne persiste qu'à `save_as`).
    #[test]
    fn undo_and_redo_toggle_annotation_visibility() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);
        let mut session = EditSession::open(&path).unwrap();

        assert!(!session.can_undo());
        session
            .add_highlight_annotation(0, [100.0, 600.0, 300.0, 630.0], (1.0, 1.0, 0.0), vec![])
            .unwrap();
        assert!(session.can_undo());
        assert!(!session.can_redo());

        let page_num = session.doc.page(0).unwrap().object_ref.unwrap().num;

        let annots_after_add = session
            .current(page_num)
            .unwrap()
            .as_dict()
            .unwrap()
            .get("Annots")
            .cloned();
        assert!(matches!(annots_after_add, Some(Object::Array(items)) if items.len() == 1));

        assert!(session.undo());
        let annots_after_undo = session
            .current(page_num)
            .unwrap()
            .as_dict()
            .unwrap()
            .get("Annots")
            .cloned();
        assert!(
            annots_after_undo.is_none()
                || matches!(annots_after_undo, Some(Object::Array(items)) if items.is_empty())
        );
        assert!(session.can_redo());

        assert!(session.redo());
        let annots_after_redo = session
            .current(page_num)
            .unwrap()
            .as_dict()
            .unwrap()
            .get("Annots")
            .cloned();
        assert!(matches!(annots_after_redo, Some(Object::Array(items)) if items.len() == 1));

        std::fs::remove_file(&path).ok();
    }

    /// Bout en bout sur un vrai formulaire : remplir un champ, sauvegarder,
    /// rouvrir, vérifier que `/V` a la nouvelle valeur **et** qu'un vrai
    /// glyphe est produit par l'apparence régénérée (pas juste `/V` mis à
    /// jour sans effet visible).
    #[test]
    fn set_form_field_value_persists_and_renders_after_reopen() {
        let bytes = include_bytes!("../../pdf-core/tests/fixtures/acroform_textfield.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session
            .set_form_field_value("name_field", "Ada Lovelace")
            .unwrap();

        let out_path = write_fixture(b"placeholder-for-unique-name-2");
        session.save_as(&out_path).unwrap();

        let reopened_bytes = std::fs::read(&out_path).unwrap();
        let doc = pdf_core::Document::open(reopened_bytes).unwrap();
        let root = doc.root().unwrap();
        let acroform = doc.get(root.get("AcroForm").unwrap()).unwrap();
        let fields = doc
            .get(acroform.as_dict().unwrap().get("Fields").unwrap())
            .unwrap();
        let field_ref = fields.as_array().unwrap()[0].as_reference().unwrap();
        let field = doc.resolve(field_ref).unwrap();
        assert_eq!(
            field
                .as_dict()
                .unwrap()
                .get("V")
                .and_then(|o| o.as_text_string()),
            Some("Ada Lovelace".to_string())
        );

        let page = doc.page(0).unwrap();
        let content = doc.page_content(&page).unwrap();
        let display = Interpreter::run_page_with_annotations(&doc, &page, &content).unwrap();
        let glyph_count = display
            .items
            .iter()
            .filter(|i| matches!(i, pdf_core::display::DisplayItem::Glyph { .. }))
            .count();
        assert!(
            glyph_count >= "Ada Lovelace".len(),
            "expected at least one glyph per character of the filled value, got {glyph_count}"
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// `form_fields` retrouve le champ texte du fixture avec son nom/rect,
    /// et reflète immédiatement une valeur déjà posée par
    /// `set_form_field_value` dans la même session (lue via `current`, pas
    /// `doc.resolve` — voir la doc de `form_fields`).
    #[test]
    fn form_fields_lists_field_and_reflects_pending_value() {
        let bytes = include_bytes!("../../pdf-core/tests/fixtures/acroform_textfield.pdf").to_vec();
        let path = write_fixture(&bytes);
        let mut session = EditSession::open(&path).unwrap();

        let fields = session.form_fields().unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "name_field");
        assert_eq!(fields[0].value, "");

        session
            .set_form_field_value("name_field", "Ada Lovelace")
            .unwrap();
        let fields = session.form_fields().unwrap();
        assert_eq!(fields[0].value, "Ada Lovelace");

        std::fs::remove_file(&path).ok();
    }

    /// Texte de chaque page d'un document rouvert, dans l'ordre — sert à
    /// vérifier l'ordre/le contenu des pages après manipulation, plus
    /// simple à lire dans un message d'échec qu'une comparaison de
    /// références d'objets.
    fn page_texts(doc: &pdf_core::Document) -> Vec<String> {
        (0..doc.page_count().unwrap())
            .map(|i| {
                let page = doc.page(i).unwrap();
                let content = doc.page_content(&page).unwrap();
                pdf_text::extract_text(
                    &pdf_core::interp::Interpreter::run_page(doc, page.resources.clone(), &content)
                        .unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn insert_delete_move_rotate_survive_save_and_reopen() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);
        let mut session = EditSession::open(&path).unwrap();
        assert_eq!(session.page_count().unwrap(), 5);

        // Insère une page blanche en tête, supprime l'ancienne page 3
        // (index 3 après l'insertion, donc "Page 3" d'origine), déplace la
        // dernière page en seconde position, pivote la nouvelle page 0.
        session
            .insert_blank_page(0, [0.0, 0.0, 400.0, 400.0])
            .unwrap();
        session.delete_page(3).unwrap();
        let last = session.page_count().unwrap() - 1;
        session.move_page(last, 1).unwrap();
        session.rotate_page(0, 90).unwrap();

        let out_path = write_fixture(b"page-manip-out");
        session.save_as(&out_path).unwrap();

        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        assert_eq!(reopened.page_count().unwrap(), 5);
        assert_eq!(reopened.page(0).unwrap().rotate, 90);

        let texts = page_texts(&reopened);
        // Ordre attendu : [blank, Page 5, Page 1, Page 2, Page 4] — Page 3
        // supprimée, Page 5 (dernière, indice 4 après insertion) déplacée
        // en position 1.
        assert!(
            texts[0].is_empty(),
            "expected the inserted page to be blank, got {:?}",
            texts[0]
        );
        assert!(texts[1].contains("Page 5"), "got {:?}", texts);
        assert!(texts[2].contains("Page 1"), "got {:?}", texts);
        assert!(texts[3].contains("Page 2"), "got {:?}", texts);
        assert!(texts[4].contains("Page 4"), "got {:?}", texts);
        assert!(
            !texts.iter().any(|t| t.contains("Page 3")),
            "Page 3 should have been deleted, got {:?}",
            texts
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    #[test]
    fn undo_restores_page_order_after_delete() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);
        let mut session = EditSession::open(&path).unwrap();

        session.delete_page(1).unwrap();
        assert_eq!(session.page_count().unwrap(), 4);
        assert!(session.undo());
        assert_eq!(session.page_count().unwrap(), 5);
        // Annuler la première opération de page annule aussi l'aplatissement
        // de l'arbre : `/Root` repointe vers l'arbre d'origine, et `page_tree`
        // ne doit plus désigner le nœud aplati devenu orphelin (audit
        // 2026-10-26 #6). Ce test vérifiait jusqu'ici l'inverse.
        assert!(session.page_tree.is_none());
        assert!(!session.can_undo());

        std::fs::remove_file(&path).ok();
    }

    /// Fusion de documents : les pages d'un second fichier réel doivent
    /// apparaître, dans l'ordre, à la suite du premier — avec leur
    /// contenu **et** leurs polices intégrées réellement copiés (pas
    /// juste des références qui pointeraient dans le vide).
    #[test]
    fn merge_document_appends_real_pages_with_their_resources() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        let other_bytes =
            include_bytes!("../../pdf-core/tests/fixtures/embedded_truetype_font.pdf").to_vec();
        let other = pdf_core::Document::open(other_bytes).unwrap();

        let base = pdf_core::Document::open(bytes.clone()).unwrap();
        let base_object_count = base.object_count();
        let other_object_count = other.object_count();

        let mut session = EditSession::open(&path).unwrap();
        session.merge_document(&other).unwrap();
        assert_eq!(session.page_count().unwrap(), 6);

        let out_path = write_fixture(b"merge-doc-out");
        session.save_as(&out_path).unwrap();

        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        assert_eq!(reopened.page_count().unwrap(), 6);
        // AUDIT_FIXES_2026-09-03.md #5 : la fusion ne doit copier que les
        // pages de `other` (via `/Parent`, elle embarquerait sinon tout son
        // arbre de pages, potentiellement plusieurs fois si `other` a
        // plusieurs pages qui partagent le même nœud `/Pages` parent).
        assert!(
            reopened.object_count() <= base_object_count + other_object_count,
            "merging should not copy more objects than the total present in both source files \
             (base: {base_object_count}, other: {other_object_count}, got: {})",
            reopened.object_count()
        );
        let last_page = reopened.page(5).unwrap();
        let content = reopened.page_content(&last_page).unwrap();
        let display = pdf_core::interp::Interpreter::run_page(
            &reopened,
            last_page.resources.clone(),
            &content,
        )
        .unwrap();
        let has_real_outline = display.items.iter().any(|item| {
            matches!(
                item,
                pdf_core::display::DisplayItem::Glyph { outline: Some(o), .. } if !o.is_empty()
            )
        });
        assert!(
            has_real_outline,
            "expected the merged page's embedded TrueType font to still resolve real glyph outlines"
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// Découpage : extraire un sous-ensemble de pages doit produire un
    /// fichier autonome, réouvrable indépendamment, avec le bon nombre de
    /// pages et le bon contenu — sans dépendre du fichier source.
    #[test]
    fn extract_pages_produces_a_standalone_reopenable_subset() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let doc = pdf_core::Document::open(bytes).unwrap();

        let extracted = extract_pages(&doc, &[1, 3]).unwrap();
        let reopened = pdf_core::Document::open(extracted).unwrap();
        assert_eq!(reopened.page_count().unwrap(), 2);

        let texts = page_texts(&reopened);
        assert!(texts[0].contains("Page 2"), "got {:?}", texts);
        assert!(texts[1].contains("Page 4"), "got {:?}", texts);
    }

    /// AUDIT_FIXES_2026-09-03.md #5 : `extract_pages` sur une seule page ne
    /// doit copier **que** cette page et ce qu'elle référence, pas tout
    /// l'arbre de pages du document source via `/Parent` (`Page` -> `/Pages`
    /// -> `/Kids` -> toutes les autres pages). Avant le correctif,
    /// `pdf-cli split` produisait un fichier contenant 5 `/Type /Page` pour
    /// une seule page extraite.
    #[test]
    fn extract_pages_does_not_leak_the_rest_of_the_page_tree() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let doc = pdf_core::Document::open(bytes).unwrap();

        let extracted = extract_pages(&doc, &[0]).unwrap();
        let reopened = pdf_core::Document::open(extracted.clone()).unwrap();
        assert_eq!(reopened.page_count().unwrap(), 1);
        assert!(
            reopened.object_count() < 10,
            "expected a small, self-contained object graph, got {} objects",
            reopened.object_count()
        );

        // Le test le plus fort : aucune trace, même dans les octets bruts,
        // du texte des pages non extraites.
        assert!(
            !extracted.windows(b"Page 2".len()).any(|w| w == b"Page 2"),
            "bytes from other pages must not be copied into the extracted file at all"
        );
    }

    /// `export_optimized` doit produire un fichier autonome avec toutes les
    /// pages, dans l'ordre, sans corruption — la "compaction" attendue par
    /// le critère de sortie du Sprint 15-16.
    #[test]
    fn export_optimized_preserves_all_pages_in_order() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let doc = pdf_core::Document::open(bytes).unwrap();

        let optimized = export_optimized(&doc).unwrap();
        let reopened = pdf_core::Document::open(optimized).unwrap();
        assert_eq!(reopened.page_count().unwrap(), 5);
        let texts = page_texts(&reopened);
        for (i, text) in texts.iter().enumerate() {
            assert!(
                text.contains(&format!("Page {}", i + 1)),
                "expected page {i} to still say 'Page {}', got {:?}",
                i + 1,
                text
            );
        }
    }

    /// Insérer une image JPEG comme page doit produire une page dont la
    /// taille correspond aux dimensions réelles de l'image et dont le
    /// rendu produit effectivement un pixel décodé (pas juste une image
    /// "positionnée mais non décodée", voir `pdf-core::image`).
    #[test]
    fn insert_image_page_persists_and_renders_after_reopen() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);
        let jpeg_bytes = include_bytes!("../../pdf-core/tests/fixtures/sample_image.jpg");

        let mut session = EditSession::open(&path).unwrap();
        session.insert_image_page(0, jpeg_bytes).unwrap();
        assert_eq!(session.page_count().unwrap(), 6);

        let out_path = write_fixture(b"insert-image-out");
        session.save_as(&out_path).unwrap();

        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        let page = reopened.page(0).unwrap();
        assert_eq!(page.media_box, [0.0, 0.0, 64.0, 48.0]);

        let content = reopened.page_content(&page).unwrap();
        let display =
            pdf_core::interp::Interpreter::run_page(&reopened, page.resources.clone(), &content)
                .unwrap();
        let decoded_image = display.items.iter().find_map(|item| match item {
            pdf_core::display::DisplayItem::Image { pixels, .. } => pixels.as_ref(),
            _ => None,
        });
        let image = decoded_image.expect("expected the inserted image to actually decode");
        assert_eq!((image.width, image.height), (64, 48));

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// Sprint 17+, 6a : une annotation `/FreeText` ajoutée doit persister
    /// et produire de vrais glyphes au rendu après réouverture — pas juste
    /// une entrée `/Contents` inerte.
    #[test]
    fn add_free_text_annotation_persists_and_renders_after_reopen() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session
            .add_free_text_annotation(
                0,
                [50.0, 50.0, 250.0, 80.0],
                "Nouvelle note",
                14.0,
                (0.0, 0.0, 0.0),
            )
            .unwrap();

        let out_path = write_fixture(b"free-text-out");
        session.save_as(&out_path).unwrap();

        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        let page = reopened.page(0).unwrap();
        let content = reopened.page_content(&page).unwrap();
        let display =
            pdf_core::interp::Interpreter::run_page_with_annotations(&reopened, &page, &content)
                .unwrap();

        let glyph_count = display
            .items
            .iter()
            .filter(|i| matches!(i, pdf_core::display::DisplayItem::Glyph { .. }))
            .count();
        // Le contenu de base ("Page 1 - Hello, PDF Manager!") produit déjà
        // des glyphes : on vérifie juste qu'il y en a *plus* qu'avant,
        // preuve que l'annotation a bien ajouté du texte réel.
        let base_display =
            pdf_core::interp::Interpreter::run_page(&reopened, page.resources.clone(), &content)
                .unwrap();
        let base_glyph_count = base_display
            .items
            .iter()
            .filter(|i| matches!(i, pdf_core::display::DisplayItem::Glyph { .. }))
            .count();
        assert!(
            glyph_count > base_glyph_count,
            "expected the FreeText annotation to add glyphs on top of the base page content"
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// Sprint 17+, 6b : remplacer une région de texte par superposition ne
    /// doit ni modifier ni supprimer le flux de contenu d'origine (le texte
    /// "caché" reste extractible — seulement recouvert visuellement), et
    /// doit produire un rectangle de fond plein **et** le nouveau texte au
    /// rendu final.
    #[test]
    fn replace_text_with_overlay_covers_without_deleting_original_content() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session
            .replace_text_with_overlay(
                0,
                [72.0, 715.0, 400.0, 735.0],
                "Texte remplacé",
                18.0,
                (0.0, 0.0, 0.0),
                (1.0, 1.0, 1.0),
            )
            .unwrap();

        let out_path = write_fixture(b"overlay-out");
        session.save_as(&out_path).unwrap();

        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        let page = reopened.page(0).unwrap();
        let content = reopened.page_content(&page).unwrap();

        // Le flux de contenu original doit rester intact : le texte "caché"
        // est toujours là, seulement recouvert au rendu.
        let original_text = pdf_text::extract_text(
            &pdf_core::interp::Interpreter::run_page(&reopened, page.resources.clone(), &content)
                .unwrap(),
        );
        assert!(
            original_text.contains("Page 1"),
            "original content stream should be untouched, got {original_text:?}"
        );

        // Le rendu final (avec annotations) doit montrer un rectangle blanc
        // plein (le cache) et le nouveau texte.
        let display =
            pdf_core::interp::Interpreter::run_page_with_annotations(&reopened, &page, &content)
                .unwrap();
        let has_white_cover = display.items.iter().any(|item| {
            matches!(
                item,
                pdf_core::display::DisplayItem::Path {
                    fill_color: pdf_core::display::Color::Rgb(r, g, b),
                    ..
                } if *r > 0.99 && *g > 0.99 && *b > 0.99
            )
        });
        assert!(has_white_cover, "expected an opaque white cover rectangle");

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// Le test qui distingue, à lui seul, un vrai caviardage d'un simple
    /// cache visuel. Voir le test juste au-dessus,
    /// `replace_text_with_overlay_covers_without_deleting_original_content`,
    /// qui prouve l'inverse pour l'édition 6b. Après `redact_region` suivi
    /// d'une sauvegarde puis d'une réouverture, le texte originellement
    /// présent dans la zone caviardée ne doit plus être extractible du
    /// tout, pas seulement masqué au rendu.
    #[test]
    fn redact_region_actually_removes_the_underlying_text() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        // Localise "Hello" dynamiquement plutôt que de coder en dur un
        // rectangle, pour ne pas dépendre d'une mise en page précise du
        // fixture.
        let original = pdf_core::Document::open(bytes.clone()).unwrap();
        let page0 = original.page(0).unwrap();
        let content0 = original.page_content(&page0).unwrap();
        let display0 =
            pdf_core::interp::Interpreter::run_page(&original, page0.resources.clone(), &content0)
                .unwrap();
        let page_text = pdf_text::extract_page_text(&display0);
        let hits = page_text.find_matches("Hello");
        assert!(!hits.is_empty(), "fixture should contain \"Hello\"");
        let hit = &hits[0];
        // Marge généreuse : la boîte de caviardage n'a pas besoin d'être
        // pixel-parfaite, seulement de couvrir la zone trouvée.
        let rect = [hit.x0 - 2.0, hit.y0 - 4.0, hit.x1 + 2.0, hit.y1 + 4.0];

        let mut session = EditSession::open(&path).unwrap();
        session.redact_region(0, rect).unwrap();

        let out_path = write_fixture(b"redact-out");
        // `save_redacted`, pas `save_as` : voir sa doc — une sauvegarde
        // incrémentale laisserait l'ancien flux de contenu ("Hello" inclus)
        // physiquement présent dans le fichier, juste superseded dans la
        // xref.
        session.save_redacted(&out_path).unwrap();

        let out_bytes = std::fs::read(&out_path).unwrap();
        // Le test le plus fort possible pour un vrai caviardage : le texte
        // retiré n'est même plus présent quelque part dans les octets bruts
        // du fichier (pas seulement inatteignable en le reparsant
        // normalement) — ce qu'une simple sauvegarde incrémentale ne
        // garantirait pas (voir `save_redacted`). Cible la ligne complète de
        // la page 0 précisément ("Page 1 - Hello...") plutôt que juste
        // "Hello" tout court : ce mot légitime survit (compressé, donc pas
        // recherchable tel quel en octets bruts) sur les pages 2 à 5, qui ne
        // doivent pas être touchées — vérifié plus bas via un reparsing
        // normal plutôt qu'un scan d'octets.
        assert!(
            !out_bytes
                .windows(b"Page 1 - Hello".len())
                .any(|w| w == b"Page 1 - Hello"),
            "the literal redacted line must not survive anywhere in the saved file's raw bytes"
        );

        let reopened = pdf_core::Document::open(out_bytes).unwrap();
        let page = reopened.page(0).unwrap();
        let content = reopened.page_content(&page).unwrap();
        let display =
            pdf_core::interp::Interpreter::run_page(&reopened, page.resources.clone(), &content)
                .unwrap();
        let remaining_text = pdf_text::extract_text(&display);

        assert!(
            !remaining_text.contains("Hello"),
            "\"Hello\" should have been removed from the content stream, got {remaining_text:?}"
        );
        // La ligne entière ("Page 1 - Hello, PDF Manager!") est un unique
        // opérateur `Tj` dans ce fixture (voir `pdf-core/tests/fixtures/README.md`) :
        // la retirer retire donc toute la ligne, pas seulement "Hello" — la
        // granularité assumée de cette première passe (voir la doc de
        // module de `redact`), pas un bug. Ce qui doit en revanche survivre :
        // le rectangle tracé par ailleurs sur la page (loin de la zone
        // caviardée) et le contenu des *autres* pages, non concernées.
        let has_stroked_rect = display.items.iter().any(|item| {
            matches!(
                item,
                pdf_core::display::DisplayItem::Path {
                    paint: pdf_core::display::PaintOp::Stroke,
                    ..
                }
            )
        });
        assert!(
            has_stroked_rect,
            "unrelated path content outside the redacted zone should survive"
        );

        let page1 = reopened.page(1).unwrap();
        let content1 = reopened.page_content(&page1).unwrap();
        let display1 =
            pdf_core::interp::Interpreter::run_page(&reopened, page1.resources.clone(), &content1)
                .unwrap();
        assert!(
            pdf_text::extract_text(&display1).contains("Page 2"),
            "redaction on page 0 must not affect other pages"
        );

        // Une zone vide de contenu doit échouer plutôt que de prétendre
        // avoir réussi sans rien avoir retiré.
        let mut session2 = EditSession::open(&out_path).unwrap();
        assert!(session2
            .redact_region(0, [500.0, 10.0, 590.0, 40.0])
            .is_err());

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// AUDIT_FIXES_2026-09-03.md #3 : une annotation `/FreeText` (avec son
    /// flux d'apparence `/AP`) dont `/Rect` intersecte la zone caviardée doit
    /// disparaître elle aussi, pas seulement le flux de contenu de la page —
    /// sinon le texte "masqué" reste lisible dans l'annotation.
    #[test]
    fn redact_region_also_removes_intersecting_annotations() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        let rect = [100.0, 500.0, 300.0, 530.0];
        let mut session = EditSession::open(&path).unwrap();
        session
            .add_free_text_annotation(0, rect, "SECRETANNOT", 14.0, (0.0, 0.0, 0.0))
            .unwrap();
        session.redact_region(0, rect).unwrap();

        let out_path = write_fixture(b"redact-annot-out");
        session.save_redacted(&out_path).unwrap();

        let out_bytes = std::fs::read(&out_path).unwrap();
        assert!(
            !out_bytes
                .windows(b"SECRETANNOT".len())
                .any(|w| w == b"SECRETANNOT"),
            "the annotation's text must not survive anywhere in the saved file's raw bytes"
        );
        let hex_form: Vec<u8> = "SECRETANNOT"
            .bytes()
            .flat_map(|b| {
                let hi = b'0' + (b >> 4);
                let lo = b'0' + (b & 0x0f);
                [hi, lo]
            })
            .collect();
        assert!(
            !out_bytes
                .windows(hex_form.len())
                .any(|w| w == hex_form.as_slice()),
            "the annotation's text must not survive in hex-string form either"
        );

        let reopened = pdf_core::Document::open(out_bytes).unwrap();
        let page = reopened.page(0).unwrap();
        let annots_count = page
            .dict
            .get("Annots")
            .and_then(|o| reopened.get(o).ok())
            .and_then(|o| o.as_array().map(|a| a.len()))
            .unwrap_or(0);
        assert_eq!(
            annots_count, 0,
            "the intersecting FreeText annotation should have been removed from /Annots"
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// AUDIT_FIXES_2026-09-03.md #3, variante formulaire : un widget de champ
    /// texte rempli (`/V`, `/AP`) dont `/Rect` intersecte la zone caviardée
    /// doit être retiré de `/Annots` **et** de `/Kids` de son champ parent.
    #[test]
    fn redact_region_removes_intersecting_form_field_widget() {
        let bytes = include_bytes!("../../pdf-core/tests/fixtures/acroform_textfield.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        let field = session
            .form_fields()
            .unwrap()
            .into_iter()
            .next()
            .expect("fixture should have at least one text field");
        session
            .set_form_field_value(&field.name, "SECRETVALUE")
            .unwrap();

        let rect = field.rect;
        session.redact_region(0, rect).unwrap();

        let out_path = write_fixture(b"redact-field-out");
        session.save_redacted(&out_path).unwrap();
        let out_bytes = std::fs::read(&out_path).unwrap();
        assert!(
            !out_bytes
                .windows(b"SECRETVALUE".len())
                .any(|w| w == b"SECRETVALUE"),
            "the filled field value must not survive anywhere in the saved file's raw bytes"
        );

        let reopened = pdf_core::Document::open(out_bytes).unwrap();
        let page = reopened.page(0).unwrap();
        let annots_count = page
            .dict
            .get("Annots")
            .and_then(|o| reopened.get(o).ok())
            .and_then(|o| o.as_array().map(|a| a.len()))
            .unwrap_or(0);
        assert_eq!(
            annots_count, 0,
            "the intersecting field widget should have been removed from /Annots"
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// L'annotation retirée ne doit plus apparaître dans `/Annots` après
    /// réouverture, et le compte de références doit diminuer d'exactement 1.
    #[test]
    fn remove_annotation_deletes_the_reference_and_persists() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session
            .add_highlight_annotation(0, [100.0, 600.0, 300.0, 630.0], (1.0, 1.0, 0.0), vec![])
            .unwrap();
        session
            .add_free_text_annotation(0, [50.0, 50.0, 250.0, 80.0], "Note", 14.0, (0.0, 0.0, 0.0))
            .unwrap();
        assert_eq!(session.page_annotation_refs(0).unwrap().len(), 2);

        session.remove_annotation(0, 0).unwrap();
        assert_eq!(session.page_annotation_refs(0).unwrap().len(), 1);

        let out_path = write_fixture(b"remove-annot-out");
        session.save_as(&out_path).unwrap();

        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        let page = reopened.page(0).unwrap();
        let annots = page
            .dict
            .get("Annots")
            .and_then(|o| o.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        assert_eq!(annots, 1);

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    #[test]
    fn set_annotation_rect_moves_and_rescales_quad_points_and_persists() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session
            .add_highlight_annotation(0, [100.0, 600.0, 300.0, 630.0], (1.0, 1.0, 0.0), vec![])
            .unwrap();

        // Déplacement pur (même taille) : translation de +50/+20.
        session
            .set_annotation_rect(0, 0, [150.0, 620.0, 350.0, 650.0])
            .unwrap();

        let out_path = write_fixture(b"move-annot-out");
        session.save_as(&out_path).unwrap();

        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        let page = reopened.page(0).unwrap();
        let annot_ref = page
            .dict
            .get("Annots")
            .and_then(|o| reopened.get(o).ok())
            .and_then(|a| a.as_array().map(|v| v.to_vec()))
            .unwrap();
        let annot = reopened.get(&annot_ref[0]).unwrap();
        let dict = annot.as_dict().unwrap();
        let rect: Vec<f64> = dict
            .get("Rect")
            .and_then(|o| o.as_array())
            .unwrap()
            .iter()
            .map(num)
            .collect();
        assert_eq!(rect, vec![150.0, 620.0, 350.0, 650.0]);

        // QuadPoints doit avoir suivi le même déplacement (largeur/hauteur
        // inchangées), pas être resté à l'ancienne position.
        let quad: Vec<f64> = dict
            .get("QuadPoints")
            .and_then(|o| o.as_array())
            .unwrap()
            .iter()
            .map(num)
            .collect();
        assert_eq!(quad[0], 150.0); // coin haut-gauche x
        assert_eq!(quad[1], 650.0); // coin haut-gauche y

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// `checkbox_fields` retrouve la case du fixture (décochée initialement,
    /// `/AS /Off`) avec son état "coché" (`on_state`, `"Yes"` pour ce
    /// fixture reportlab) — voir la doc de `checkbox_fields` sur pourquoi
    /// c'est le seul champ `/Btn` de ce fixture à être listé (pas de
    /// bouton-poussoir/radio groupé ici).
    #[test]
    fn checkbox_fields_lists_the_unchecked_field() {
        let bytes = include_bytes!("../../pdf-core/tests/fixtures/acroform_checkbox.pdf").to_vec();
        let path = write_fixture(&bytes);
        let session = EditSession::open(&path).unwrap();

        let fields = session.checkbox_fields().unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "agree_field");
        assert!(!fields[0].checked);
        assert_eq!(fields[0].on_state, "Yes");

        std::fs::remove_file(&path).ok();
    }

    /// `set_checkbox_field_value` coche la case (`/AS`+`/V` -> l'état "on"),
    /// puis la décoche (`/AS`+`/V` -> `/Off`) — persistance vérifiée après
    /// sauvegarde incrémentale + réouverture pour les deux sens.
    #[test]
    fn set_checkbox_field_value_toggles_and_persists() {
        let bytes = include_bytes!("../../pdf-core/tests/fixtures/acroform_checkbox.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session
            .set_checkbox_field_value("agree_field", true)
            .unwrap();
        assert!(session.checkbox_fields().unwrap()[0].checked);

        let out_path = write_fixture(b"checkbox-checked-out");
        session.save_as(&out_path).unwrap();
        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        let root = reopened.root().unwrap();
        let acroform = reopened.get(root.get("AcroForm").unwrap()).unwrap();
        let fields = reopened
            .get(acroform.as_dict().unwrap().get("Fields").unwrap())
            .unwrap();
        let field_ref = fields.as_array().unwrap()[0].as_reference().unwrap();
        let field = reopened.resolve(field_ref).unwrap();
        let dict = field.as_dict().unwrap();
        assert_eq!(dict.get("AS").and_then(|o| o.as_name()), Some("Yes"));
        assert_eq!(dict.get("V").and_then(|o| o.as_name()), Some("Yes"));

        // `/AS` coché doit bien changer ce qui est effectivement rendu :
        // `resolve_normal_appearance` doit résoudre l'état `/AP /N /Yes`
        // (un flux différent, contenant la marque de coche) plutôt que
        // `/Off` (généralement vide ou juste la bordure).
        let page = reopened.page(0).unwrap();
        let content = reopened.page_content(&page).unwrap();
        let display_checked =
            Interpreter::run_page_with_annotations(&reopened, &page, &content).unwrap();
        let unchecked_bytes = std::fs::read(&path).unwrap();
        let unchecked_doc = pdf_core::Document::open(unchecked_bytes).unwrap();
        let unchecked_page = unchecked_doc.page(0).unwrap();
        let unchecked_content = unchecked_doc.page_content(&unchecked_page).unwrap();
        let display_unchecked = Interpreter::run_page_with_annotations(
            &unchecked_doc,
            &unchecked_page,
            &unchecked_content,
        )
        .unwrap();
        assert_ne!(
            display_checked.items.len(),
            display_unchecked.items.len(),
            "checked/unchecked appearances should render a different number of display items"
        );

        // Décocher à nouveau, sur une session fraîche ouverte sur le fichier
        // déjà coché.
        let mut session2 = EditSession::open(&out_path).unwrap();
        session2
            .set_checkbox_field_value("agree_field", false)
            .unwrap();
        assert!(!session2.checkbox_fields().unwrap()[0].checked);
        let out_path2 = write_fixture(b"checkbox-unchecked-out");
        session2.save_as(&out_path2).unwrap();
        let reopened2 = pdf_core::Document::open(std::fs::read(&out_path2).unwrap()).unwrap();
        let root2 = reopened2.root().unwrap();
        let acroform2 = reopened2.get(root2.get("AcroForm").unwrap()).unwrap();
        let fields2 = reopened2
            .get(acroform2.as_dict().unwrap().get("Fields").unwrap())
            .unwrap();
        let field_ref2 = fields2.as_array().unwrap()[0].as_reference().unwrap();
        let field2 = reopened2.resolve(field_ref2).unwrap();
        assert_eq!(
            field2
                .as_dict()
                .unwrap()
                .get("AS")
                .and_then(|o| o.as_name()),
            Some("Off")
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
        std::fs::remove_file(&out_path2).ok();
    }

    /// `radio_groups` retrouve le groupe du fixture (2 options, "red" déjà
    /// sélectionnée à la génération) — vérifie aussi qu'un seul groupe est
    /// listé (pas un par widget-enfant).
    #[test]
    fn radio_groups_lists_the_group_with_initial_selection() {
        let bytes = include_bytes!("../../pdf-core/tests/fixtures/acroform_radio.pdf").to_vec();
        let path = write_fixture(&bytes);
        let session = EditSession::open(&path).unwrap();

        let groups = session.radio_groups().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "color_choice");
        assert_eq!(groups[0].options.len(), 2);
        assert_eq!(groups[0].options[0].on_state, "red");
        assert!(groups[0].options[0].selected);
        assert_eq!(groups[0].options[1].on_state, "blue");
        assert!(!groups[0].options[1].selected);

        std::fs::remove_file(&path).ok();
    }

    /// `set_radio_group_value` bascule la sélection vers l'autre option : le
    /// widget nouvellement choisi passe à son propre état "coché", l'ancien
    /// repasse à `/Off`, `/V` du champ suit — persistance vérifiée après
    /// réouverture, et un seul widget reste coché dans le fichier final.
    #[test]
    fn set_radio_group_value_switches_selection_and_persists() {
        let bytes = include_bytes!("../../pdf-core/tests/fixtures/acroform_radio.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session.set_radio_group_value("color_choice", 1).unwrap();

        let groups = session.radio_groups().unwrap();
        assert!(!groups[0].options[0].selected);
        assert!(groups[0].options[1].selected);

        let out_path = write_fixture(b"radio-switch-out");
        session.save_as(&out_path).unwrap();

        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        let root = reopened.root().unwrap();
        let acroform = reopened.get(root.get("AcroForm").unwrap()).unwrap();
        let fields = reopened
            .get(acroform.as_dict().unwrap().get("Fields").unwrap())
            .unwrap();
        let field_ref = fields.as_array().unwrap()[0].as_reference().unwrap();
        let field = reopened.resolve(field_ref).unwrap();
        let field_dict = field.as_dict().unwrap();
        assert_eq!(field_dict.get("V").and_then(|o| o.as_name()), Some("blue"));

        let kids = field_dict.get("Kids").and_then(|o| o.as_array()).unwrap();
        let selected_count = kids
            .iter()
            .filter_map(|o| o.as_reference())
            .filter_map(|r| reopened.resolve(r).ok())
            .filter(|kid| {
                let dict = kid.as_dict().unwrap();
                dict.get("AS").and_then(|o| o.as_name()) != Some("Off")
            })
            .count();
        assert_eq!(
            selected_count, 1,
            "exactly one radio widget should remain checked"
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// `choice_fields` retrouve le champ liste/menu du fixture (3 options,
    /// "Apple" déjà sélectionnée à la génération, `/Opt` en paires
    /// `[libellé, code]` dont seul le premier élément est utilisé — voir la
    /// doc de `choice_fields`).
    #[test]
    fn choice_fields_lists_the_field_with_initial_selection() {
        let bytes = include_bytes!("../../pdf-core/tests/fixtures/acroform_choice.pdf").to_vec();
        let path = write_fixture(&bytes);
        let session = EditSession::open(&path).unwrap();

        let fields = session.choice_fields().unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "fruit_choice");
        assert_eq!(fields[0].options, vec!["Apple", "Banana", "Cherry"]);
        assert_eq!(fields[0].selected_index, Some(0));

        std::fs::remove_file(&path).ok();
    }

    /// `set_choice_field_value` change la sélection et régénère l'apparence
    /// (au moins un glyphe rendu) ; `/V` et la sélection persistent après
    /// réouverture.
    #[test]
    fn set_choice_field_value_switches_and_persists() {
        let bytes = include_bytes!("../../pdf-core/tests/fixtures/acroform_choice.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session.set_choice_field_value("fruit_choice", 2).unwrap();
        assert_eq!(session.choice_fields().unwrap()[0].selected_index, Some(2));

        let out_path = write_fixture(b"choice-switch-out");
        session.save_as(&out_path).unwrap();

        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        let root = reopened.root().unwrap();
        let acroform = reopened.get(root.get("AcroForm").unwrap()).unwrap();
        let fields = reopened
            .get(acroform.as_dict().unwrap().get("Fields").unwrap())
            .unwrap();
        let field_ref = fields.as_array().unwrap()[0].as_reference().unwrap();
        let field = reopened.resolve(field_ref).unwrap();
        assert_eq!(
            field
                .as_dict()
                .unwrap()
                .get("V")
                .and_then(|o| o.as_text_string()),
            Some("Cherry".to_string())
        );

        let page = reopened.page(0).unwrap();
        let content = reopened.page_content(&page).unwrap();
        let display = Interpreter::run_page_with_annotations(&reopened, &page, &content).unwrap();
        let glyph_count = display
            .items
            .iter()
            .filter(|i| matches!(i, pdf_core::display::DisplayItem::Glyph { .. }))
            .count();
        assert!(
            glyph_count >= "Cherry".len(),
            "expected at least one glyph per character of the selected option, got {glyph_count}"
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// `set_annotation_style` régénère l'apparence d'un `/Highlight` avec
    /// une nouvelle couleur/opacité — vérifié directement sur le rendu (pas
    /// seulement sur `/C`/`/AP` du dictionnaire), et la géométrie (`/Rect`)
    /// reste inchangée.
    #[test]
    fn set_annotation_style_changes_highlight_color_and_opacity() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session
            .add_highlight_annotation(0, [100.0, 600.0, 300.0, 630.0], (1.0, 1.0, 0.0), vec![])
            .unwrap();
        session
            .set_annotation_style(0, 0, (0.2, 0.4, 0.9), 0.7)
            .unwrap();

        let out_path = write_fixture(b"highlight-style-out");
        session.save_as(&out_path).unwrap();
        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        let page = reopened.page(0).unwrap();
        let content = reopened.page_content(&page).unwrap();
        let display = Interpreter::run_page_with_annotations(&reopened, &page, &content).unwrap();
        let path_item = display
            .items
            .iter()
            .rev()
            .find_map(|i| match i {
                pdf_core::display::DisplayItem::Path {
                    fill_color,
                    fill_alpha,
                    ..
                } => Some((*fill_color, *fill_alpha)),
                _ => None,
            })
            .expect("expected a filled path for the highlight appearance");
        assert_eq!(path_item.0, pdf_core::display::Color::Rgb(0.2, 0.4, 0.9));
        assert!((path_item.1 - 0.7).abs() < 1e-6);

        // Rect inchangé : seule l'apparence a été régénérée.
        let annots = reopened.page(0).unwrap().dict.get("Annots").cloned();
        let annot_ref = reopened.get(&annots.unwrap()).unwrap().as_array().unwrap()[0]
            .as_reference()
            .unwrap();
        let rect: Vec<f64> = reopened
            .resolve(annot_ref)
            .unwrap()
            .as_dict()
            .unwrap()
            .get("Rect")
            .and_then(|o| o.as_array())
            .unwrap()
            .iter()
            .map(num)
            .collect();
        assert_eq!(rect, vec![100.0, 600.0, 300.0, 630.0]);

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// `set_annotation_style` sur un `/Underline` régénère la ligne tracée
    /// avec une nouvelle couleur/opacité — vérifié sur `stroke_color`/
    /// `stroke_alpha` du rendu (opacité de *trait*, pas de remplissage,
    /// contrairement au surlignage).
    #[test]
    fn set_annotation_style_changes_underline_color_and_opacity() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session
            .add_underline_annotation(0, [100.0, 600.0, 300.0, 630.0], (1.0, 0.0, 0.0))
            .unwrap();
        session
            .set_annotation_style(0, 0, (0.0, 0.8, 0.1), 0.5)
            .unwrap();

        let out_path = write_fixture(b"underline-style-out");
        session.save_as(&out_path).unwrap();
        let reopened = pdf_core::Document::open(std::fs::read(&out_path).unwrap()).unwrap();
        let page = reopened.page(0).unwrap();
        let content = reopened.page_content(&page).unwrap();
        let display = Interpreter::run_page_with_annotations(&reopened, &page, &content).unwrap();
        let path_item = display
            .items
            .iter()
            .rev()
            .find_map(|i| match i {
                pdf_core::display::DisplayItem::Path {
                    stroke_color,
                    stroke_alpha,
                    ..
                } => Some((*stroke_color, *stroke_alpha)),
                _ => None,
            })
            .expect("expected a stroked path for the underline appearance");
        assert_eq!(path_item.0, pdf_core::display::Color::Rgb(0.0, 0.8, 0.1));
        assert!((path_item.1 - 0.5).abs() < 1e-6);

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// `set_annotation_style` refuse explicitement un `/FreeText` (voir la
    /// doc de la méthode) plutôt que de silencieusement écraser son texte.
    #[test]
    fn set_annotation_style_rejects_free_text() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let path = write_fixture(&bytes);

        let mut session = EditSession::open(&path).unwrap();
        session
            .add_free_text_annotation(0, [50.0, 50.0, 250.0, 80.0], "Note", 14.0, (0.0, 0.0, 0.0))
            .unwrap();
        let err = session
            .set_annotation_style(0, 0, (1.0, 0.0, 0.0), 1.0)
            .unwrap_err();
        assert!(err.contains("FreeText") || err.contains("unsupported"));

        std::fs::remove_file(&path).ok();
    }

    /// Audit 2026-10-26 #26 : `copy_object_recursive` suivait chaque
    /// référence par un appel récursif. Une chaîne `3 0 R → 4 0 R → …` de
    /// 50 000 maillons (fusion ou extraction d'un document hostile)
    /// débordait la pile et faisait tomber le processus. La copie est
    /// désormais itérative : elle se termine et recopie toute la chaîne.
    #[test]
    fn copy_object_recursive_handles_a_very_long_reference_chain() {
        const CHAIN: u32 = 50_000;
        let mut bytes = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        let mut push = |bytes: &mut Vec<u8>, body: String| {
            offsets.push(bytes.len());
            let num = offsets.len();
            bytes.extend_from_slice(format!("{num} 0 obj\n{body}\nendobj\n").as_bytes());
        };
        push(&mut bytes, "<< /Type /Catalog /Pages 2 0 R >>".to_string());
        push(
            &mut bytes,
            "<< /Type /Pages /Kids [] /Count 0 >>".to_string(),
        );
        // Objets 3..=CHAIN+2 : chacun pointe sur le suivant, le dernier est vide.
        for num in 3..CHAIN + 2 {
            push(&mut bytes, format!("[{} 0 R]", num + 1));
        }
        push(&mut bytes, "[]".to_string());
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
        let source = Document::open(bytes).unwrap();

        let mut pending = std::collections::BTreeMap::new();
        let mut next_num = 1u32;
        let mut copy_map = std::collections::HashMap::new();
        let copied = copy_object_recursive(
            &source,
            &Object::Reference(ObjRef::new(3, 0)),
            &mut pending,
            &mut next_num,
            &mut copy_map,
            &CopyRules::default(),
        )
        .unwrap();

        assert_eq!(copied, Object::Reference(ObjRef::new(1, 0)));
        assert_eq!(pending.len(), CHAIN as usize);
        assert_eq!(next_num, CHAIN + 1);
    }

    // ---- Audit 2026-10-26, priorité 3 (caviardage et intégrité du fichier) ----

    /// PDF dont les objets `1..=n` ont pour corps `objects` (objet 1 =
    /// catalogue) ; `trailer_extra` est ajouté tel quel au trailer.
    fn pdf_from_objects(objects: &[String], trailer_extra: &str) -> Vec<u8> {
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
            "trailer\n<< /Size {} /Root 1 0 R {trailer_extra} >>\nstartxref\n{xref_offset}\n%%EOF",
            offsets.len() + 1
        ));
        bytes.extend_from_slice(xref.as_bytes());
        bytes
    }

    fn stream(dict_entries: &str, data: &str) -> String {
        format!(
            "<< {dict_entries} /Length {} >>\nstream\n{data}\nendstream",
            data.len()
        )
    }

    const HELVETICA: &str = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";

    /// Vrai si `needle` apparaît dans `bytes`, en clair ou en hexadécimal
    /// (majuscules ou minuscules) : `write_object` écrit toute chaîne en
    /// hexadécimal, si bien qu'une simple recherche d'octets manquerait une
    /// valeur réécrite par le moteur.
    fn leaks(bytes: &[u8], needle: &str) -> bool {
        let hex_upper: String = needle.bytes().map(|b| format!("{b:02X}")).collect();
        let hex_lower = hex_upper.to_lowercase();
        [
            needle.as_bytes(),
            hex_upper.as_bytes(),
            hex_lower.as_bytes(),
        ]
        .iter()
        .any(|n| bytes.windows(n.len()).any(|w| w == *n))
    }

    /// Chemin de sortie temporaire unique, même entre tests parallèles du
    /// même processus (l'horloge de macOS n'a qu'une résolution d'une
    /// microseconde, d'où le compteur).
    fn temp_output(name: &str) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("pdf-edit-test-{}-{n}-{name}", std::process::id()))
    }

    /// Audit 2026-10-26 #3 : caviarder deux zones de la même page dans la
    /// même session. Le second caviardage repartait du flux *d'origine* et la
    /// première zone réapparaissait dans le fichier sauvegardé.
    #[test]
    fn second_redaction_on_a_page_keeps_the_first_one() {
        let bytes = pdf_from_objects(
            &[
                "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
                    .to_string(),
                stream(
                    "",
                    "BT /F1 24 Tf 72 700 Td (SECRETALPHA) Tj ET \
                     BT /F1 24 Tf 72 500 Td (SECRETBRAVO) Tj ET \
                     BT /F1 24 Tf 72 300 Td (visible) Tj ET",
                ),
                HELVETICA.to_string(),
            ],
            "",
        );
        let mut session = EditSession::from_bytes(bytes, b"").unwrap();
        session
            .redact_region(0, [60.0, 690.0, 400.0, 730.0])
            .unwrap();
        session
            .redact_region(0, [60.0, 490.0, 400.0, 530.0])
            .unwrap();

        let out = temp_output("double-redaction.pdf");
        session.save_redacted(&out).unwrap();
        let saved = std::fs::read(&out).unwrap();
        let text = page_texts(&pdf_core::Document::open(saved.clone()).unwrap()).join("\n");
        assert!(
            !text.contains("SECRETALPHA"),
            "première zone réapparue : {text}"
        );
        assert!(!text.contains("SECRETBRAVO"), "{text}");
        assert!(
            text.contains("visible"),
            "le reste de la page doit survivre : {text}"
        );
        assert!(!leaks(&saved, "SECRETALPHA") && !leaks(&saved, "SECRETBRAVO"));
        std::fs::remove_file(&out).ok();
    }

    /// Audit 2026-10-26 #5 : le texte d'un Form XObject caviardé restait dans
    /// le fichier (le `Do` était retiré, pas l'entrée `/XObject`), de même
    /// que la vignette de page `/Thumb`.
    #[test]
    fn redacted_form_xobject_and_page_thumbnail_leave_the_file() {
        let bytes = pdf_from_objects(
            &[
                "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Resources << /Font << /F1 5 0 R >> /XObject << /Fx 6 0 R >> >> \
                 /Contents 4 0 R /Thumb 7 0 R >>"
                    .to_string(),
                stream(
                    "",
                    "q 1 0 0 1 72 600 cm /Fx Do Q BT /F1 12 Tf 72 300 Td (visible) Tj ET",
                ),
                HELVETICA.to_string(),
                stream(
                    "/Type /XObject /Subtype /Form /BBox [0 0 200 50] \
                     /Resources << /Font << /F1 5 0 R >> >>",
                    "BT /F1 12 Tf 0 10 Td (SECRETXOBJ) Tj ET",
                ),
                stream(
                    "/Type /XObject /Subtype /Image /Width 11 /Height 1 \
                     /ColorSpace /DeviceGray /BitsPerComponent 8",
                    "THUMBSECRET",
                ),
            ],
            "",
        );
        let mut session = EditSession::from_bytes(bytes, b"").unwrap();
        session
            .redact_region(0, [60.0, 590.0, 300.0, 660.0])
            .unwrap();

        let out = temp_output("xobject-redaction.pdf");
        session.save_redacted(&out).unwrap();
        let saved = std::fs::read(&out).unwrap();
        assert!(
            !leaks(&saved, "SECRETXOBJ"),
            "le Form XObject caviardé est resté"
        );
        assert!(
            !leaks(&saved, "THUMBSECRET"),
            "la vignette de page est restée"
        );
        let text = page_texts(&pdf_core::Document::open(saved).unwrap()).join("\n");
        assert!(text.contains("visible"), "{text}");
        std::fs::remove_file(&out).ok();
    }

    /// Audit 2026-10-26 #4 : après `delete_page(0)`, l'index 0 désigne
    /// l'ancienne page 1. Le surlignage s'accrochait à la page supprimée.
    #[test]
    fn annotation_after_a_page_deletion_lands_on_the_page_now_at_that_index() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let mut session = EditSession::from_bytes(bytes, b"").unwrap();
        session.delete_page(0).unwrap();
        session
            .add_highlight_annotation(0, [10.0, 10.0, 50.0, 50.0], (1.0, 1.0, 0.0), Vec::new())
            .unwrap();

        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        assert_eq!(doc.page_count().unwrap(), 4);
        let page = doc.page(0).unwrap();
        let annots = page
            .dict
            .get("Annots")
            .map(|a| doc.get(a).unwrap())
            .and_then(|a| a.as_array().map(<[Object]>::len));
        assert_eq!(
            annots,
            Some(1),
            "l'annotation doit être sur la nouvelle page 0"
        );
        assert!(
            page_texts(&doc)[0].contains("Page 2"),
            "{:?}",
            page_texts(&doc)
        );
    }

    /// Audit 2026-10-26 #6 : `delete_page(0)`, `undo()`, `delete_page(1)`.
    /// La session annonçait 4 pages, le fichier sauvegardé en gardait 5.
    #[test]
    fn page_operation_after_undoing_the_first_one_reaches_the_saved_file() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let mut session = EditSession::from_bytes(bytes, b"").unwrap();
        session.delete_page(0).unwrap();
        assert!(session.undo());
        session.delete_page(1).unwrap();

        assert_eq!(session.page_count().unwrap(), 4);
        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        assert_eq!(
            doc.page_count().unwrap(),
            4,
            "la suppression doit être sauvegardée"
        );
        let texts = page_texts(&doc);
        assert!(
            texts[0].contains("Page 1") && texts[1].contains("Page 3"),
            "{texts:?}"
        );
    }

    /// Un `redo` de la première opération de page doit réactiver l'arbre
    /// aplati qu'un `undo` avait désactivé.
    #[test]
    fn redo_of_the_first_page_operation_reactivates_the_flat_tree() {
        let bytes =
            include_bytes!("../../pdf-core/tests/fixtures/multipage_classic_xref.pdf").to_vec();
        let mut session = EditSession::from_bytes(bytes, b"").unwrap();
        session.delete_page(0).unwrap();
        assert!(session.undo());
        assert!(session.redo());
        assert_eq!(session.page_count().unwrap(), 4);
        session.delete_page(0).unwrap();
        assert_eq!(session.page_count().unwrap(), 3);
        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        assert_eq!(doc.page_count().unwrap(), 3);
    }

    /// Catalogue de deux pages : la page 0 porte un lien `/Link` dont la
    /// destination est la page 1, qui contient `OTHERPAGE`.
    fn two_pages_with_a_link() -> Vec<u8> {
        pdf_from_objects(
            &[
                "<< /Type /Catalog /Pages 2 0 R /Outlines 9 0 R >>".to_string(),
                "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Resources << /Font << /F1 7 0 R >> >> /Contents 5 0 R /Annots [8 0 R] >>"
                    .to_string(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Resources << /Font << /F1 7 0 R >> >> /Contents 6 0 R >>"
                    .to_string(),
                stream("", "BT /F1 12 Tf 72 700 Td (first) Tj ET"),
                stream("", "BT /F1 12 Tf 72 700 Td (OTHERPAGE) Tj ET"),
                HELVETICA.to_string(),
                "<< /Type /Annot /Subtype /Link /Rect [0 0 10 10] /Dest [4 0 R /Fit] >>"
                    .to_string(),
                "<< /Type /Outlines /Count 0 >>".to_string(),
            ],
            "",
        )
    }

    /// Audit 2026-10-26 #8 : extraire la page 0 seule suivait le `/Dest` du
    /// lien jusqu'à la page 1, puis son `/Parent` jusqu'à tout l'arbre.
    #[test]
    fn extracting_one_page_does_not_follow_a_link_to_another_page() {
        let source = pdf_core::Document::open(two_pages_with_a_link()).unwrap();
        let extracted = extract_pages(&source, &[0]).unwrap();
        assert!(
            !leaks(&extracted, "OTHERPAGE"),
            "la page liée a été embarquée"
        );
        let doc = pdf_core::Document::open(extracted).unwrap();
        assert_eq!(doc.page_count().unwrap(), 1);
        assert!(page_texts(&doc)[0].contains("first"));
    }

    /// Catalogue de `doc` rouvert.
    fn catalog(doc: &pdf_core::Document) -> Dictionary {
        doc.get(doc.trailer().get("Root").unwrap())
            .unwrap()
            .as_dict()
            .cloned()
            .unwrap()
    }

    /// Audit 2026-10-26 #7 : l'export complet gardait un catalogue réduit à
    /// `/Type` + `/Pages`. Formulaire, signets et `/Info` doivent survivre.
    #[test]
    fn whole_document_export_keeps_form_outlines_and_info() {
        let form = include_bytes!("../../pdf-core/tests/fixtures/acroform_textfield.pdf").to_vec();
        let exported = export_optimized(&pdf_core::Document::open(form).unwrap()).unwrap();
        let doc = pdf_core::Document::open(exported).unwrap();
        let acroform = catalog(&doc)
            .get("AcroForm")
            .map(|a| doc.get(a).unwrap())
            .expect("/AcroForm doit être conservé");
        let fields = acroform.as_dict().unwrap().get("Fields").unwrap();
        assert_eq!(
            doc.get(fields).unwrap().as_array().map(<[Object]>::len),
            Some(1)
        );

        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R /PageLabels << /Nums [0 << /S /r >>] >> >>"
                .to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>".to_string(),
            stream("", ""),
            "<< /Type /Outlines /Count 0 >>".to_string(),
        ];
        objects.push("<< /Title (Mon titre) >>".to_string());
        let bytes = pdf_from_objects(&objects, "/Info 6 0 R");
        let exported = export_optimized(&pdf_core::Document::open(bytes).unwrap()).unwrap();
        let doc = pdf_core::Document::open(exported).unwrap();
        let root = catalog(&doc);
        assert!(root.get("Outlines").is_some(), "signets perdus");
        assert!(
            root.get("PageLabels").is_some(),
            "étiquettes de pages perdues"
        );
        let info = doc
            .get(doc.trailer().get("Info").expect("/Info perdu"))
            .unwrap();
        assert!(info.as_dict().unwrap().get("Title").is_some());
    }

    /// Audit 2026-10-26 #7, sauvegarde caviardée : le formulaire est conservé,
    /// mais sans le champ dont le widget a été caviardé (sa valeur `/V`
    /// ressortait sinon par `/Fields`), et sans métadonnées XMP, `/Info` ni
    /// arbre de structure, qui peuvent contenir le texte caviardé.
    #[test]
    fn redacted_save_keeps_other_fields_but_drops_redacted_ones_and_metadata() {
        let bytes = pdf_from_objects(
            &[
                "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [5 0 R 6 0 R] >> \
                 /Metadata 7 0 R /StructTreeRoot 8 0 R >>"
                    .to_string(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
                 /Resources << /Font << /F1 9 0 R >> >> /Contents 4 0 R /Annots [5 0 R 6 0 R] >>"
                    .to_string(),
                stream("", "BT /F1 12 Tf 72 300 Td (visible) Tj ET"),
                "<< /Type /Annot /Subtype /Widget /FT /Tx /T (fa) /V (SECRETFIELD) \
                 /Rect [72 700 272 720] /P 3 0 R >>"
                    .to_string(),
                "<< /Type /Annot /Subtype /Widget /FT /Tx /T (fb) /V (KEEPFIELD) \
                 /Rect [72 500 272 520] /P 3 0 R >>"
                    .to_string(),
                stream("/Type /Metadata /Subtype /XML", "<x>SECRETXMP</x>"),
                "<< /Type /StructTreeRoot /K << /S /P /ActualText (SECRETSTRUCT) >> >>".to_string(),
                HELVETICA.to_string(),
                "<< /Title (SECRETINFO) >>".to_string(),
            ],
            "/Info 10 0 R",
        );
        let mut session = EditSession::from_bytes(bytes, b"").unwrap();
        session
            .redact_region(0, [60.0, 690.0, 300.0, 730.0])
            .unwrap();

        let out = temp_output("form-redaction.pdf");
        session.save_redacted(&out).unwrap();
        let saved = std::fs::read(&out).unwrap();
        for secret in ["SECRETFIELD", "SECRETXMP", "SECRETSTRUCT", "SECRETINFO"] {
            assert!(
                !leaks(&saved, secret),
                "{secret} ressort de la sauvegarde caviardée"
            );
        }

        let doc = pdf_core::Document::open(saved).unwrap();
        let acroform = doc
            .get(catalog(&doc).get("AcroForm").expect("/AcroForm perdu"))
            .unwrap();
        let fields = doc
            .get(acroform.as_dict().unwrap().get("Fields").unwrap())
            .unwrap();
        let names: Vec<Vec<u8>> = fields
            .as_array()
            .unwrap()
            .iter()
            .map(|f| match doc.get(f).unwrap().as_dict().unwrap().get("T") {
                Some(Object::String(s)) => s.clone(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(
            names,
            vec![b"fb".to_vec()],
            "seul le champ non caviardé reste"
        );
        std::fs::remove_file(&out).ok();
    }

    /// Audit 2026-10-26 #9 : des modifications ne doivent jamais être écrites
    /// en clair dans un PDF chiffré. Sans modification, les octets d'origine
    /// sont renvoyés tels quels : `save_incremental` y ajoutait sinon un
    /// trailer sans `/Encrypt`, et imprimer un PDF chiffré non modifié
    /// produisait un fichier illisible.
    #[test]
    fn encrypted_documents_are_returned_untouched_and_never_edited_in_clear() {
        let bytes = include_bytes!("../../pdf-core/tests/fixtures/encrypted_rc4.pdf").to_vec();
        let mut session = EditSession::from_bytes(bytes.clone(), b"").unwrap();

        let unchanged = session.to_bytes().unwrap();
        assert!(
            unchanged == bytes,
            "document non modifié : {} octets renvoyés au lieu des {} d'origine",
            unchanged.len(),
            bytes.len()
        );
        assert!(pdf_core::Document::open(unchanged).unwrap().is_encrypted());

        session
            .add_highlight_annotation(0, [10.0, 10.0, 50.0, 50.0], (1.0, 1.0, 0.0), Vec::new())
            .unwrap();
        let err = session.to_bytes().unwrap_err();
        assert!(err.contains("chiffré"), "{err}");
        let out = temp_output("encrypted-edit.pdf");
        assert!(session.save_as(&out).is_err());
        assert!(!out.exists(), "aucun fichier ne doit être écrit");
    }

    // ---- Audit 2026-10-26, constats restants de pdf-edit (#21-#25, #39) ----

    /// Dictionnaire résolu de `obj` (référence ou valeur directe).
    fn dict_of(doc: &pdf_core::Document, obj: &Object) -> Dictionary {
        doc.get(obj).unwrap().as_dict().cloned().unwrap()
    }

    /// Éléments du tableau `obj` (référence ou valeur directe).
    fn array_of(doc: &pdf_core::Document, obj: &Object) -> Vec<Object> {
        doc.get(obj).unwrap().as_array().unwrap().to_vec()
    }

    /// Une page portant un surlignage dont `/QuadPoints` compte `quad`.
    fn page_with_highlight_quad(quad: &str) -> Vec<u8> {
        pdf_from_objects(
            &[
                "<< /Type /Catalog /Pages 2 0 R >>".into(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [4 0 R] >>".into(),
                format!(
                    "<< /Type /Annot /Subtype /Highlight /Rect [10 10 50 30] \
                     /QuadPoints [{quad}] >>"
                ),
            ],
            "",
        )
    }

    /// Audit 2026-10-26 #21 : déplacer un surlignage dont `/QuadPoints` a une
    /// longueur impaire paniquait (`pair[1]` hors bornes).
    #[test]
    fn moving_a_highlight_with_odd_quad_points_does_not_panic() {
        let mut session =
            EditSession::from_bytes(page_with_highlight_quad("10 30 50 30 10 10 50"), b"").unwrap();
        session
            .set_annotation_rect(0, 0, [110.0, 110.0, 150.0, 130.0])
            .unwrap();
        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        let annot = dict_of(&doc, &Object::Reference(ObjRef::new(4, 0)));
        assert!(
            annot.get("QuadPoints").is_none(),
            "aucun quadrilatère complet : la clé est retirée"
        );

        // 8 + 1 nombres : le quadrilatère complet est déplacé, le reste ignoré.
        let mut session =
            EditSession::from_bytes(page_with_highlight_quad("10 30 50 30 10 10 50 10 99"), b"")
                .unwrap();
        session
            .set_annotation_rect(0, 0, [110.0, 110.0, 150.0, 130.0])
            .unwrap();
        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        let annot = dict_of(&doc, &Object::Reference(ObjRef::new(4, 0)));
        let quad: Vec<f64> = annot
            .get("QuadPoints")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(num)
            .collect();
        assert_eq!(
            quad,
            vec![110.0, 130.0, 150.0, 130.0, 110.0, 110.0, 150.0, 110.0]
        );
    }

    /// Une page portant un champ texte `nom` dont le widget est fusionné au
    /// champ.
    fn page_with_text_field() -> Vec<u8> {
        pdf_from_objects(
            &[
                "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >>".into(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [4 0 R] >>".into(),
                "<< /Type /Annot /Subtype /Widget /FT /Tx /T (nom) /Rect [10 10 150 30] \
                 /P 3 0 R >>"
                    .into(),
            ],
            "",
        )
    }

    /// Octets décodés du flux `/AP /N` de l'annotation `annot`.
    fn appearance_bytes(doc: &pdf_core::Document, annot: &Dictionary) -> Vec<u8> {
        let ap = dict_of(doc, annot.get("AP").unwrap());
        let Object::Stream(stream) = doc.get(ap.get("N").unwrap()).unwrap() else {
            panic!("/AP /N n'est pas un flux");
        };
        pdf_core::filters::decode_stream(&stream).unwrap()
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    /// Audit 2026-10-26 #22 : le texte saisi était écrit en UTF-8 brut dans
    /// `/V` et dans le flux d'apparence (police WinAnsi), d'où « Ã©tÃ© ».
    #[test]
    fn form_value_is_written_as_a_pdf_text_string_and_drawn_in_winansi() {
        let mut session = EditSession::from_bytes(page_with_text_field(), b"").unwrap();
        session.set_form_field_value("nom", "été €").unwrap();
        assert_eq!(session.form_fields().unwrap()[0].value, "été €");

        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        let field = dict_of(&doc, &Object::Reference(ObjRef::new(4, 0)));
        let mut expected = vec![0xFE, 0xFF];
        for unit in "été €".encode_utf16() {
            expected.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(field.get("V"), Some(&Object::String(expected)));
        assert_eq!(
            field.get("V").unwrap().as_text_string().as_deref(),
            Some("été €")
        );

        let content = appearance_bytes(&doc, &field);
        assert!(
            contains(&content, &[0xE9, b't', 0xE9, b' ', 0x80]),
            "« été € » doit être dessiné en WinAnsi : {content:?}"
        );
        assert!(!contains(&content, &[0xC3, 0xA9]), "UTF-8 dans l'apparence");

        // Un texte ASCII reste écrit tel quel (PDFDocEncoding).
        let mut session = EditSession::from_bytes(page_with_text_field(), b"").unwrap();
        session.set_form_field_value("nom", "abc (1)").unwrap();
        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        let field = dict_of(&doc, &Object::Reference(ObjRef::new(4, 0)));
        assert_eq!(field.get("V"), Some(&Object::String(b"abc (1)".to_vec())));
        assert!(contains(
            &appearance_bytes(&doc, &field),
            b"(abc \\(1\\)) Tj"
        ));
    }

    /// Audit 2026-10-26 #22, côté annotation `/FreeText` : `/Contents` et
    /// l'apparence.
    #[test]
    fn free_text_contents_and_appearance_are_properly_encoded() {
        let mut session = EditSession::from_bytes(page_with_text_field(), b"").unwrap();
        session
            .add_free_text_annotation(0, [10.0, 50.0, 150.0, 80.0], "Noël", 12.0, (0.0, 0.0, 0.0))
            .unwrap();
        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        let page = doc.page(0).unwrap();
        let annots = array_of(&doc, page.dict.get("Annots").unwrap());
        let annot = dict_of(&doc, annots.last().unwrap());
        let contents = annot.get("Contents").unwrap();
        assert!(matches!(contents, Object::String(s) if s.starts_with(&[0xFE, 0xFF])));
        assert_eq!(contents.as_text_string().as_deref(), Some("Noël"));
        let content = appearance_bytes(&doc, &annot);
        assert!(contains(&content, b"(No\xEBl) Tj"), "{content:?}");
    }

    /// Document de deux pages dont le nœud `/Pages` porte un `/CropBox` hérité.
    fn pages_with_inherited_crop_box() -> Vec<u8> {
        pdf_from_objects(
            &[
                "<< /Type /Catalog /Pages 2 0 R >>".into(),
                "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 200] \
                 /CropBox [10 20 110 120] >>"
                    .into(),
                "<< /Type /Page /Parent 2 0 R >>".into(),
                "<< /Type /Page /Parent 2 0 R /CropBox [0 0 50 50] >>".into(),
            ],
            "",
        )
    }

    fn crop_box_of(page: &pdf_core::page::Page) -> Option<Vec<f64>> {
        page.dict
            .get("CropBox")
            .and_then(|o| o.as_array())
            .map(|a| a.iter().map(num).collect())
    }

    /// Audit 2026-10-26 #23 : un `/CropBox` hérité d'un nœud `/Pages` était
    /// perdu dès que la page changeait de parent (opération de page, fusion,
    /// extraction).
    #[test]
    fn inherited_crop_box_survives_page_operations_merge_and_extraction() {
        let inherited = Some(vec![10.0, 20.0, 110.0, 120.0]);
        let own = Some(vec![0.0, 0.0, 50.0, 50.0]);

        let mut session = EditSession::from_bytes(pages_with_inherited_crop_box(), b"").unwrap();
        session.rotate_page(1, 90).unwrap();
        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        let pages = doc.pages().unwrap();
        assert_eq!(crop_box_of(&pages[0]), inherited);
        assert_eq!(crop_box_of(&pages[1]), own, "le /CropBox propre est gardé");

        let source = pdf_core::Document::open(pages_with_inherited_crop_box()).unwrap();
        let mut session = EditSession::from_bytes(pages_with_inherited_crop_box(), b"").unwrap();
        session.merge_document(&source).unwrap();
        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        let pages = doc.pages().unwrap();
        assert_eq!(pages.len(), 4);
        assert_eq!(crop_box_of(&pages[2]), inherited, "page fusionnée");

        let extracted = pdf_core::Document::open(extract_pages(&source, &[0]).unwrap()).unwrap();
        assert_eq!(crop_box_of(&extracted.pages().unwrap()[0]), inherited);
        let exported = pdf_core::Document::open(export_optimized(&source).unwrap()).unwrap();
        assert_eq!(crop_box_of(&exported.pages().unwrap()[0]), inherited);
    }

    /// Deux pages ; `/AcroForm` (indirect) avec un champ `a` sur la page 1, un
    /// champ `b` sur la page 2, un groupe `g` avec un widget sur chaque page ;
    /// un signet vers chaque page (par `/Dest` puis par une action `GoTo`).
    fn two_pages_with_form_and_outlines() -> Vec<u8> {
        pdf_from_objects(
            &[
                // 1
                "<< /Type /Catalog /Pages 2 0 R /AcroForm 5 0 R /Outlines 11 0 R >>".into(),
                // 2
                "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 200] >>".into(),
                // 3, 4
                "<< /Type /Page /Parent 2 0 R /Annots [6 0 R 9 0 R] >>".into(),
                "<< /Type /Page /Parent 2 0 R /Annots [7 0 R 10 0 R] >>".into(),
                // 5
                "<< /Fields [6 0 R 7 0 R 8 0 R] /CO [6 0 R] >>".into(),
                // 6, 7 : champs fusionnés avec leur widget.
                "<< /Type /Annot /Subtype /Widget /FT /Tx /T (a) /Rect [0 0 10 10] /P 3 0 R >>"
                    .into(),
                "<< /Type /Annot /Subtype /Widget /FT /Tx /T (b) /Rect [0 0 10 10] /P 4 0 R >>"
                    .into(),
                // 8 : groupe à deux widgets (9 sur la page 1, 10 sur la page 2).
                "<< /FT /Btn /T (g) /Kids [9 0 R 10 0 R] >>".into(),
                "<< /Type /Annot /Subtype /Widget /Parent 8 0 R /Rect [0 0 10 10] >>".into(),
                "<< /Type /Annot /Subtype /Widget /Parent 8 0 R /Rect [0 0 10 10] >>".into(),
                // 11 : signets.
                "<< /Type /Outlines /First 12 0 R /Last 13 0 R /Count 2 >>".into(),
                "<< /Title (Un) /Parent 11 0 R /Next 13 0 R /Dest [3 0 R /Fit] >>".into(),
                "<< /Title (Deux) /Parent 11 0 R /Prev 12 0 R \
                 /A << /S /GoTo /D [4 0 R /Fit] >> >>"
                    .into(),
            ],
            "",
        )
    }

    /// `/T` des champs de `/AcroForm /Fields` du catalogue de `doc`.
    fn field_names(doc: &pdf_core::Document) -> Vec<String> {
        let acroform = dict_of(doc, catalog(doc).get("AcroForm").unwrap());
        array_of(doc, acroform.get("Fields").unwrap())
            .iter()
            .map(|f| {
                dict_of(doc, f)
                    .get("T")
                    .and_then(|t| t.as_text_string())
                    .unwrap_or_default()
            })
            .collect()
    }

    /// Audit 2026-10-26 #25 : supprimer une page laissait dans `/Fields` les
    /// champs dont tous les widgets étaient sur elle, et des signets vers elle.
    #[test]
    fn deleting_a_page_prunes_its_form_fields_and_outline_destinations() {
        let mut session = EditSession::from_bytes(two_pages_with_form_and_outlines(), b"").unwrap();
        session.delete_page(0).unwrap();
        let names: Vec<String> = session
            .form_fields()
            .unwrap()
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(
            names,
            vec!["b".to_string()],
            "état courant, avant sauvegarde"
        );

        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        assert_eq!(doc.page_count().unwrap(), 1);
        assert_eq!(field_names(&doc), vec!["b".to_string(), "g".to_string()]);
        let acroform = dict_of(&doc, catalog(&doc).get("AcroForm").unwrap());
        assert!(array_of(&doc, acroform.get("CO").unwrap()).is_empty());
        let group = dict_of(&doc, &Object::Reference(ObjRef::new(8, 0)));
        assert_eq!(
            group.get("Kids"),
            Some(&Object::Array(vec![Object::Reference(ObjRef::new(10, 0))])),
            "le groupe ne garde que le widget de la page restante"
        );
        let first = dict_of(&doc, &Object::Reference(ObjRef::new(12, 0)));
        assert!(first.get("Dest").is_none(), "signet vers la page supprimée");
        assert_eq!(first.get("Title"), Some(&Object::String(b"Un".to_vec())));
        let second = dict_of(&doc, &Object::Reference(ObjRef::new(13, 0)));
        assert!(second.get("A").is_some(), "signet vers la page restante");

        // L'annulation restaure tout.
        assert!(session.undo());
        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        assert_eq!(doc.page_count().unwrap(), 2);
        assert_eq!(field_names(&doc), vec!["a", "b", "g"]);
        let first = dict_of(&doc, &Object::Reference(ObjRef::new(12, 0)));
        assert!(first.get("Dest").is_some());
    }

    /// Une page avec un champ texte `nom` ; `/AcroForm` direct dans le
    /// catalogue, avec `/DR` (police `/Helv`) et `/DA`.
    fn one_page_form(field: &str, other: &str) -> Vec<u8> {
        pdf_from_objects(
            &[
                format!(
                    "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R{other}] \
                     /DR << /Font << /Helv 5 0 R >> >> /DA (/Helv 0 Tf 0 g) >> >>"
                ),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 200] >>".into(),
                format!(
                    "<< /Type /Page /Parent 2 0 R /Annots [6 0 R{}] >>",
                    if other.is_empty() { "" } else { " 8 0 R" }
                ),
                format!("<< /FT /Tx /T ({field}) /Kids [6 0 R] >>"),
                HELVETICA.into(),
                "<< /Type /Annot /Subtype /Widget /Parent 4 0 R /Rect [10 10 150 30] /P 3 0 R >>"
                    .into(),
                "<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".into(),
                "<< /Type /Annot /Subtype /Widget /FT /Tx /T (autre) /Rect [10 50 150 70] \
                 /P 3 0 R >>"
                    .into(),
            ],
            "",
        )
    }

    /// Audit 2026-10-26 #25 : à la fusion, les widgets copiés perdaient leur
    /// `/Parent` et leurs champs n'étaient pas ajoutés à `/Fields` : le
    /// formulaire fusionné était inerte.
    #[test]
    fn merged_pages_bring_their_form_fields_along() {
        let source = pdf_core::Document::open(one_page_form("nom", " 8 0 R")).unwrap();
        let mut session = EditSession::from_bytes(one_page_form("nom", ""), b"").unwrap();
        session.merge_document(&source).unwrap();

        // L'état courant voit les champs fusionnés, avant toute sauvegarde.
        session.set_form_field_value("autre", "x").unwrap();

        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        assert_eq!(doc.page_count().unwrap(), 2);
        assert_eq!(
            field_names(&doc),
            vec!["nom", "nom_2", "autre"],
            "champ homonyme renommé"
        );
        let acroform = dict_of(&doc, catalog(&doc).get("AcroForm").unwrap());
        let fields: Vec<u32> = array_of(&doc, acroform.get("Fields").unwrap())
            .iter()
            .map(|f| f.as_reference().unwrap().num)
            .collect();
        let merged_page = &doc.pages().unwrap()[1];
        for widget in array_of(&doc, merged_page.dict.get("Annots").unwrap()) {
            let widget_num = widget.as_reference().unwrap().num;
            let dict = dict_of(&doc, &widget);
            let field = dict
                .get("Parent")
                .and_then(|p| p.as_reference())
                .map_or(widget_num, |p| p.num);
            assert!(
                fields.contains(&field),
                "widget {widget_num} relié à un champ hors de /Fields"
            );
        }
        let dr = dict_of(&doc, acroform.get("DR").unwrap());
        assert!(dict_of(&doc, dr.get("Font").unwrap()).get("Helv").is_some());

        // Une seule annulation défait la fusion entière, formulaire compris.
        assert!(session.undo());
        assert!(session.undo());
        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        assert_eq!(doc.page_count().unwrap(), 1);
        assert_eq!(field_names(&doc), vec!["nom"]);
    }

    /// Comme `pdf_from_objects`, avec une génération par objet, reportée dans
    /// l'en-tête `N G obj` et dans la table xref.
    fn pdf_with_generations(objects: &[(u16, String)]) -> Vec<u8> {
        let mut bytes = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, (gen, body)) in objects.iter().enumerate() {
            offsets.push((bytes.len(), *gen));
            bytes.extend_from_slice(format!("{} {gen} obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref_offset = bytes.len();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1);
        for (off, gen) in &offsets {
            xref.push_str(&format!("{off:010} {gen:05} n \n"));
        }
        xref.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF",
            offsets.len() + 1
        ));
        bytes.extend_from_slice(xref.as_bytes());
        bytes
    }

    /// Audit 2026-10-26 #39 : un objet de génération non nulle était réécrit
    /// `N 0 obj`, que ses références `N G R` ne désignent pas.
    #[test]
    fn rewritten_objects_keep_their_generation_number() {
        let original = pdf_with_generations(&[
            (0, "<< /Type /Catalog /Pages 2 0 R >>".into()),
            (0, "<< /Type /Pages /Kids [3 2 R] /Count 1 >>".into()),
            (
                2,
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [4 1 R] >>".into(),
            ),
            (
                1,
                "<< /Type /Annot /Subtype /Square /Rect [10 10 50 30] >>".into(),
            ),
        ]);
        let mut session = EditSession::from_bytes(original.clone(), b"").unwrap();
        session
            .set_annotation_rect(0, 0, [20.0, 20.0, 60.0, 40.0])
            .unwrap();
        session.rotate_page(0, 90).unwrap();
        let saved = session.to_bytes().unwrap();
        let update = &saved[original.len()..];
        assert!(
            contains(update, b"4 1 obj"),
            "annotation réécrite sans sa génération"
        );
        assert!(
            contains(update, b"3 2 obj"),
            "page réécrite sans sa génération"
        );
        assert!(!contains(update, b"\n4 0 obj") && !contains(update, b"\n3 0 obj"));
        assert_eq!(
            pdf_core::Document::open(saved).unwrap().pages().unwrap()[0].rotate,
            90
        );
    }

    /// Une opération de page refusée pour un indice invalide activait déjà
    /// l'arbre de pages aplati sans toucher au catalogue : les opérations de
    /// page suivantes étaient perdues à la sauvegarde.
    #[test]
    fn a_rejected_page_operation_does_not_lose_the_following_ones() {
        let mut session = EditSession::from_bytes(pages_with_inherited_crop_box(), b"").unwrap();
        assert!(session.delete_page(99).is_err());
        assert!(session.move_page(0, 99).is_err());
        assert!(session.rotate_page(99, 90).is_err());
        session.delete_page(0).unwrap();
        let doc = pdf_core::Document::open(session.to_bytes().unwrap()).unwrap();
        assert_eq!(doc.page_count().unwrap(), 1);
    }
}
