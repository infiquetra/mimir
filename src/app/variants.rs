//! Local variant controls are cleared on every pilot transition. The saved
//! baseline and the private pilot snapshot never follow the active pilot.
use crate::{
    esi::models::{CharacterFitting, CharacterSkills, DynamicItem},
    fitting::{
        variants::{Roll, Variant},
        DogmaCatalogue, ImportedFitting,
    },
};
use std::sync::Arc;

/// This handle survives switching demo characters, never a mode change.
#[derive(Debug, Default)]
pub struct DemoLibrary(pub(crate) Option<rusqlite::Connection>);

#[derive(Debug)]
pub enum Action {
    List,
    Open(i64),
    Save,
    Delete(i64),
    Resolve(i64, i64),
}

#[derive(Debug, Default)]
pub struct Workspace {
    pub editor: Option<Editor>,
    pub library: Option<Vec<(i64, String)>>,
    pub action: Option<Action>,
    pub notice: Option<&'static str>,
}

#[derive(Debug)]
pub struct Editor {
    pub id: Option<i64>,
    pub variant: Variant,
    pub flag: String,
    pub replacement: String,
    pub charge: String,
    pub manual: String,
    pub lookup: String,
    pub confirming: bool,
    pub pending: Option<(Arc<()>, String)>,
}

impl Editor {
    pub fn new(variant: Variant, id: Option<i64>) -> Self {
        let flag = variant.slots.keys().next().cloned().unwrap_or_default();
        Self {
            id,
            variant,
            flag,
            replacement: String::new(),
            charge: String::new(),
            manual: String::new(),
            lookup: String::new(),
            confirming: false,
            pending: None,
        }
    }

    pub fn select(&mut self, flag: String) {
        if self.flag != flag {
            self.manual.clear();
            self.lookup.clear();
            self.charge.clear();
            self.replacement.clear();
            self.flag = flag;
        }
    }
}

impl Workspace {
    pub fn start(
        &mut self,
        fit: &CharacterFitting,
        draft: Option<&ImportedFitting>,
        skills: Option<&CharacterSkills>,
        revision: &str,
    ) {
        let variant = Variant::new(fit, draft, skills, revision);
        *self = Self {
            editor: Some(Editor::new(variant, None)),
            ..Default::default()
        };
    }

    pub fn finish_lookup(
        &mut self,
        ticket: &Arc<()>,
        item: Option<DynamicItem>,
        dogma: Option<&DogmaCatalogue>,
    ) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let Some((active, flag)) = &editor.pending else {
            return;
        };
        if !Arc::ptr_eq(ticket, active) {
            return;
        }
        let Some(slot) = editor.variant.slots.get_mut(flag) else {
            return;
        };
        editor.pending = None;
        let result = item
            .zip(dogma)
            .ok_or("Roll unavailable · Check the original module or paste its values")
            .and_then(|(item, cat)| {
                Roll::from_attributes(
                    slot.type_id,
                    item.source_type_id(),
                    item.dogma_attributes()
                        .iter()
                        .map(|a| (a.attribute_id, a.value)),
                    true,
                    cat,
                )
            });
        self.notice = Some(match result {
            Ok(roll) => {
                slot.roll = Some(roll);
                "Public roll applied locally"
            }
            Err(message) => message,
        });
    }
}
