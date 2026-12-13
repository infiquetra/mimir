use super::{BackendMsg, MimirApp};
use crate::{
    app::variants::{Action, Editor, Workspace},
    error::{AppError, AppResult},
    esi::endpoints::{read_cached_dynamic_item, resolve_dynamic_item},
    storage::{db, repositories::variants},
};
use std::sync::Arc;

impl MimirApp {
    pub(super) fn drain_variants(&mut self) {
        let Some(action) = self.state.variants.action.take() else {
            return;
        };
        let Some(owner) = self.state.active_character_id else {
            return;
        };
        self.state.variants.notice = None;
        if let Action::Resolve(kind, item) = action {
            self.lookup_roll(kind, item);
            return;
        }
        let result = if self.state.demo {
            // Deliberately ignore any live backends parked during demo.
            if self.state.demo_variants.0.is_none() {
                self.state.demo_variants.0 = db::open_in_memory().ok();
            }
            self.state.demo_variants.0.as_ref().and_then(|db| {
                db.execute(
                    "INSERT OR IGNORE INTO characters(character_id) VALUES(?)",
                    [owner],
                )
                .ok()?;
                Some(local_action(&mut self.state.variants, db, owner, action))
            })
        } else {
            self.backends.as_ref().and_then(|b| {
                let db = b.db.lock().ok()?;
                Some(local_action(&mut self.state.variants, &db, owner, action))
            })
        };
        if !matches!(result, Some(Ok(()))) {
            self.state.variants.notice =
                Some("Local variant unavailable · Check the name and try again");
        }
    }

    fn lookup_roll(&mut self, kind: i64, item: i64) {
        if self.state.demo {
            return;
        }
        let Some(editor) = &mut self.state.variants.editor else {
            return;
        };
        let Some(backends) = &self.backends else {
            self.state.variants.notice = Some("Roll cache unavailable");
            return;
        };
        let ticket = Arc::new(());
        editor.pending = Some((ticket.clone(), editor.flag.clone()));
        if self.state.offline || self.runtime.is_none() {
            let cached = backends.db.lock().ok().and_then(|db| {
                read_cached_dynamic_item(&db, kind, item, false)
                    .ok()
                    .flatten()
            });
            self.state
                .variants
                .finish_lookup(&ticket, cached, self.dogma_catalogue.as_deref());
        } else if let Some(runtime) = &self.runtime {
            let (esi, db, tx) = (backends.esi.clone(), backends.db.clone(), self.tx.clone());
            runtime.spawn(async move {
                let item = resolve_dynamic_item(esi, db, kind, item, false).await.ok();
                tx.send(BackendMsg::RollLoaded { ticket, item });
            });
        }
    }
}

fn local_action(
    desk: &mut Workspace,
    db: &rusqlite::Connection,
    owner: i64,
    action: Action,
) -> AppResult<()> {
    match action {
        Action::List => desk.library = Some(variants::list(db, owner)?),
        Action::Open(id) => {
            desk.editor = Some(Editor::new(variants::open(db, owner, id)?, Some(id)));
            desk.library = None;
        }
        Action::Delete(id) => {
            variants::delete(db, owner, id)?;
            desk.editor = None;
            desk.library = Some(variants::list(db, owner)?);
            desk.notice = Some("Deleted local variant");
        }
        Action::Save => {
            let editor = desk
                .editor
                .as_mut()
                .ok_or_else(|| AppError::Message("Select a fit first".into()))?;
            editor.id = Some(variants::save(db, owner, editor.id, &editor.variant)?);
            desk.notice = Some("Saved locally · Game fit unchanged");
        }
        Action::Resolve(..) => unreachable!("lookup is handled separately"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::esi::models::CharacterFitting;
    use std::sync::Mutex;
    #[test]
    fn local_fit_variants_demo_uses_memory_pilot_switch_and_exit_clear_drafts() {
        let mut app = MimirApp::new(true, Arc::new(Mutex::new(Vec::new())), None, None);
        let owner = app.state.active_character_id.unwrap();
        app.state
            .variants
            .start(&CharacterFitting::default(), None, None, "embedded");
        app.state.variants.action = Some(Action::Save);
        app.drain_variants();
        let db = app.state.demo_variants.0.as_ref().unwrap();
        assert!(db.path().is_none_or(str::is_empty));
        let id = variants::list(db, owner).unwrap()[0].0;
        let other = app
            .state
            .characters
            .iter()
            .find(|c| c.character_id != owner)
            .unwrap()
            .character_id;
        app.state.set_active_character(other);
        assert!(app.state.variants.editor.is_none());
        app.state.variants.action = Some(Action::Open(id));
        app.drain_variants();
        assert!(app.state.variants.editor.is_none());
        app.state.set_active_character(owner);
        app.state.variants.action = Some(Action::Open(id));
        app.drain_variants();
        assert_eq!(app.state.variants.editor.as_ref().unwrap().id, Some(id));
        app.state.variants.action = Some(Action::Resolve(1, 2));
        app.drain_variants();
        assert!(app
            .state
            .variants
            .editor
            .as_ref()
            .unwrap()
            .pending
            .is_none());
        app.state.reset_for_mode_switch();
        assert!(app.state.demo_variants.0.is_none() && app.state.variants.editor.is_none());
    }
}
