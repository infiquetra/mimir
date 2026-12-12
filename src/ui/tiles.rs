//! Dockable `egui_tiles` workspaces (#652): four presets
//! over the eleven views, layout persistence, and the
//! extensible navigation registry.
//!
//! Each workspace owns one `egui_tiles::Tree<View>` whose
//! panes are whole views rendered by the shell's existing
//! per-view `show` functions (the shell's `Behavior`
//! impl lives in `src/app/shell.rs` beside the dispatch
//! it reuses). Adding a view in later waves means: add
//! the `View` variant, add it to exactly one preset (or a
//! new workspace), and navigation (rail list over
//! `View::ALL`, workspace switching, Quick-Sight) picks it
//! up without new keybindings — single keys stay bound to
//! the first eleven views only.
//!
//! Persistence: layouts serialize to one JSON document
//! stored through `app_settings` by the shell in live
//! mode only. [`restore_layouts`] returns `None` on ANY
//! parse or shape error so corrupted or older state
//! falls back cleanly to the default presets. Demo mode
//! never reads or writes layouts ([`should_persist_layout`]).

use egui_tiles::{Linear, LinearDir, Tile, Tiles, Tree};
use serde::{Deserialize, Serialize};

use crate::app::state::View;

/// The four dockable workspaces. Order matches the
/// `Cmd+1..4` workspace shortcuts and the rail list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Workspace {
    #[default]
    CommandDeck,
    FittingHangar,
    IndustryTrade,
    ExplorationOps,
}

impl Workspace {
    pub const ALL: [Workspace; 4] = [
        Workspace::CommandDeck,
        Workspace::FittingHangar,
        Workspace::IndustryTrade,
        Workspace::ExplorationOps,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Workspace::CommandDeck => "Command Deck",
            Workspace::FittingHangar => "Fitting & Hangar",
            Workspace::IndustryTrade => "Industry & Trade",
            Workspace::ExplorationOps => "Exploration & Ops",
        }
    }

    /// Stable persistence/tree id stem.
    pub fn id_stem(&self) -> &'static str {
        match self {
            Workspace::CommandDeck => "command_deck",
            Workspace::FittingHangar => "fitting_hangar",
            Workspace::IndustryTrade => "industry_trade",
            Workspace::ExplorationOps => "exploration_ops",
        }
    }

    pub fn index(&self) -> usize {
        Workspace::ALL.iter().position(|w| w == self).unwrap_or(0)
    }

    pub fn from_index(index: usize) -> Option<Workspace> {
        Workspace::ALL.get(index).copied()
    }

    /// The workspace whose preset contains `view`. The
    /// match is exhaustive on purpose: adding a `View`
    /// variant is a compile error here until it is
    /// consciously assigned to a workspace (and its
    /// preset), which is the extensibility contract.
    pub fn for_view(view: View) -> Workspace {
        match view {
            View::Dashboard | View::Characters | View::Wallet | View::Corporation => {
                Workspace::CommandDeck
            }
            View::Fittings | View::Assets | View::CombatAar => Workspace::FittingHangar,
            View::Industry | View::Planets | View::Market | View::Mining | View::Pantry => {
                Workspace::IndustryTrade
            }
            View::Exploration | View::Skills | View::StarMap | View::Intel | View::Settings => {
                Workspace::ExplorationOps
            }
        }
    }

    /// Views in this workspace's default preset, in
    /// layout order. Across all workspaces this covers
    /// `View::ALL` exactly once (test-pinned).
    pub fn preset_views(&self) -> &'static [View] {
        match self {
            Workspace::CommandDeck => &[
                View::Dashboard,
                View::Wallet,
                View::Characters,
                View::Corporation,
            ],
            Workspace::FittingHangar => &[View::Fittings, View::Assets, View::CombatAar],
            Workspace::IndustryTrade => &[
                View::Industry,
                View::Planets,
                View::Mining,
                View::Market,
                View::Pantry,
            ],
            Workspace::ExplorationOps => &[
                View::StarMap,
                View::Exploration,
                View::Skills,
                View::Settings,
                View::Intel,
            ],
        }
    }
}

/// Default pane tree. Each region has a tab bar, including single-view rails.
/// Valid saved arrangements remain independent of these defaults.
pub fn default_tree(workspace: Workspace) -> Tree<View> {
    tracing::debug!("[UI] building workspace preset {}", workspace.label());
    let views = workspace.preset_views();
    let mut tiles = Tiles::default();
    let panes: Vec<_> = views.iter().map(|v| tiles.insert_pane(*v)).collect();
    let root = if workspace == Workspace::CommandDeck {
        tiles.insert_tab_tile(panes)
    } else {
        let (tabbed, rest) = panes.split_at(panes.len() - 1);
        let tabs = tiles.insert_tab_tile(tabbed.to_vec());
        let rail = tiles.insert_tab_tile(rest.to_vec());
        let (dir, fraction) = match workspace {
            Workspace::FittingHangar => (LinearDir::Vertical, 0.72),
            Workspace::IndustryTrade => (LinearDir::Horizontal, 0.70),
            Workspace::ExplorationOps => (LinearDir::Horizontal, 0.72),
            Workspace::CommandDeck => unreachable!(),
        };
        tiles.insert_container(Linear::new_binary(dir, [tabs, rail], fraction))
    };
    Tree::new(egui::Id::unique(workspace.id_stem()), root, tiles)
}

/// Give the requested demo startup pane the full dock area while leaving
/// all panes in that workspace available as tabs.
pub(crate) fn demo_startup_tree(workspace: Workspace) -> Tree<View> {
    tracing::debug!(
        "[UI] building tabbed demo startup workspace {}",
        workspace.label()
    );
    Tree::new_tabs(
        egui::Id::unique(("demo_startup", workspace.id_stem())),
        workspace.preset_views().to_vec(),
    )
}

/// All pane views currently in a tree (any order).
pub fn tree_views(tree: &Tree<View>) -> Vec<View> {
    tree.tiles
        .tiles()
        .filter_map(|tile| match tile {
            Tile::Pane(view) => Some(*view),
            Tile::Container(_) => None,
        })
        .collect()
}

/// Whether `tree` currently contains a pane for `view`.
pub fn tree_contains(tree: &Tree<View>, view: View) -> bool {
    tree_views(tree).contains(&view)
}

/// Serialized layouts for all four workspaces plus the
/// active one. Versioned so older shapes fail closed
/// into the default-preset fallback.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedLayouts {
    version: u32,
    active: Workspace,
    trees: Vec<Option<Tree<View>>>,
}

const LAYOUT_VERSION: u32 = 2;

/// Serialize layouts for `app_settings` storage. `None`
/// only on a serde failure (treated as "do not persist").
pub fn serialize_layouts(trees: &[Option<Tree<View>>], active: Workspace) -> Option<String> {
    if trees.len() != Workspace::ALL.len() {
        return None;
    }
    serde_json::to_string(&PersistedLayouts {
        version: LAYOUT_VERSION,
        active,
        trees: trees.to_vec(),
    })
    .ok()
}

/// Whether a restored tree is safe to render for
/// `workspace`: non-empty, only that workspace's preset
/// views, each at most once. Anything else (foreign
/// views after a preset reshuffle, duplicates that would
/// double-render a view and clash egui ids, empty trees)
/// falls back to the preset for that workspace.
fn tree_is_valid_for(tree: &Tree<View>, workspace: Workspace) -> bool {
    let views = tree_views(tree);
    if views.is_empty() {
        return false;
    }
    let mut seen: Vec<View> = Vec::new();
    for view in views {
        if !workspace.preset_views().contains(&view) || seen.contains(&view) {
            return false;
        }
        seen.push(view);
    }
    true
}

/// Recognize only the two version 1 stock layouts whose members remain valid
/// after the preset reshuffle. Selected tabs may change without editing a dock.
fn legacy_stock_active(tree: &Tree<View>, workspace: Workspace) -> Option<View> {
    use egui_tiles::Container;
    let (expected, rail) = match workspace {
        Workspace::CommandDeck => (
            &[View::Dashboard, View::Characters, View::Corporation][..],
            View::Wallet,
        ),
        Workspace::IndustryTrade => (
            &[View::Industry, View::Planets, View::Mining][..],
            View::Market,
        ),
        _ => return None,
    };
    let root = tree.root?;
    let Tile::Container(Container::Linear(linear)) = tree.tiles.get(root)? else {
        return None;
    };
    if linear.dir != LinearDir::Horizontal
        || linear.children.len() != 2
        || linear.shares[linear.children[0]] <= 0.0
        || linear.shares[linear.children[0]] != linear.shares[linear.children[1]]
        || tree.tiles.len() != expected.len() + 3
    {
        return None;
    }
    let tabs_id = linear.children[0];
    let rail_id = linear.children[1];
    let Tile::Container(Container::Tabs(tabs)) = tree.tiles.get(tabs_id)? else {
        return None;
    };
    if tabs.children.len() != expected.len()
        || !tree.tiles.is_visible(root)
        || !tree.tiles.is_visible(tabs_id)
        || !tree.tiles.is_visible(rail_id)
        || !matches!(tree.tiles.get(rail_id), Some(Tile::Pane(view)) if *view == rail)
        || !tabs.children.iter().zip(expected).all(|(id, view)| {
            tree.tiles.is_visible(*id)
                && matches!(tree.tiles.get(*id), Some(Tile::Pane(actual)) if actual == view)
        })
    {
        return None;
    }
    let active = tabs.active?;
    if !tabs.children.contains(&active) {
        return None;
    }
    match tree.tiles.get(active)? {
        Tile::Pane(view) => Some(*view),
        _ => None,
    }
}

/// Restore layouts from persisted JSON. ANY error —
/// corrupt JSON, wrong version, wrong arity, unknown
/// view variant — returns `None` and the caller falls
/// back to [`default_tree`] presets. Individually invalid
/// trees (foreign or duplicate panes) are replaced by
/// their workspace preset while valid siblings restore.
pub fn restore_layouts(json: &str) -> Option<([Option<Tree<View>>; 4], Workspace)> {
    let persisted: PersistedLayouts = serde_json::from_str(json).ok()?;
    if !(1..=LAYOUT_VERSION).contains(&persisted.version)
        || persisted.trees.len() != Workspace::ALL.len()
    {
        return None;
    }
    let mut trees: [Option<Tree<View>>; 4] = [None, None, None, None];
    for (index, (slot, tree)) in trees.iter_mut().zip(persisted.trees).enumerate() {
        let Some(tree) = tree else { continue };
        let workspace = Workspace::ALL[index];
        if persisted.version == 1 {
            if let Some(active) = legacy_stock_active(&tree, workspace) {
                tracing::debug!(
                    "[UI] migrating legacy workspace preset {}",
                    workspace.label()
                );
                let mut replacement = default_tree(workspace);
                replacement
                    .make_active(|_, tile| matches!(tile, Tile::Pane(view) if *view == active));
                *slot = Some(replacement);
                continue;
            }
        }
        *slot = Some(if tree_is_valid_for(&tree, workspace) {
            tree
        } else {
            default_tree(workspace)
        });
    }
    Some((trees, persisted.active))
}

/// Layout persistence is live-only: demo mode writes (and
/// reads) zero disk state (AGENTS.md invariant 5).
pub fn should_persist_layout(demo: bool) -> bool {
    !demo
}

/// Debounced layout-write decision: never write (or even
/// serialize) while the pointer is down mid-drag; write
/// on the release edge, or once a pending change has
/// settled for at least a second. Split fractions change
/// every drag frame, so per-frame writes would hammer
/// SQLite on the UI thread.
pub fn layout_write_due(
    pointer_down: bool,
    just_released: bool,
    pending_age: Option<std::time::Duration>,
) -> bool {
    if pointer_down {
        return false;
    }
    if just_released {
        return true;
    }
    pending_age.is_some_and(|age| age >= std::time::Duration::from_secs(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_tiles::{Container, TileId};

    fn legacy_stock(workspace: Workspace, resized: bool) -> Tree<View> {
        let (views, rail) = match workspace {
            Workspace::CommandDeck => (
                &[View::Dashboard, View::Characters, View::Corporation][..],
                View::Wallet,
            ),
            Workspace::IndustryTrade => (
                &[View::Industry, View::Planets, View::Mining][..],
                View::Market,
            ),
            _ => unreachable!(),
        };
        let mut tiles = Tiles::default();
        let panes: Vec<_> = views.iter().map(|view| tiles.insert_pane(*view)).collect();
        let rail = tiles.insert_pane(rail);
        let tabs = tiles.insert_tab_tile(panes.clone());
        if let Some(Tile::Container(Container::Tabs(tab))) = tiles.get_mut(tabs) {
            tab.set_active(panes[1]);
        }
        let mut split = Linear::new(LinearDir::Horizontal, vec![tabs, rail]);
        if resized {
            split.shares.set_share(tabs, 2.0);
        }
        let root = tiles.insert_container(split);
        Tree::new(egui::Id::unique("legacy"), root, tiles)
    }

    #[test]
    fn migrates_legacy_stock_but_preserves_resized_layouts() {
        for workspace in [Workspace::CommandDeck, Workspace::IndustryTrade] {
            for resized in [false, true] {
                let tree = legacy_stock(workspace, resized);
                let original = serde_json::to_value(&tree).unwrap();
                let mut trees: [Option<Tree<View>>; 4] = [None, None, None, None];
                trees[workspace.index()] = Some(tree);
                let json = serde_json::to_string(&PersistedLayouts {
                    version: 1,
                    active: workspace,
                    trees: trees.to_vec(),
                })
                .unwrap();
                let (restored, _) = restore_layouts(&json).unwrap();
                let restored = restored[workspace.index()].as_ref().unwrap();
                if resized {
                    assert_eq!(serde_json::to_value(restored).unwrap(), original);
                } else {
                    assert_eq!(tree_views(restored).len(), workspace.preset_views().len());
                    let active_view = match workspace {
                        Workspace::CommandDeck => View::Characters,
                        _ => View::Planets,
                    };
                    let root = restored.root.unwrap();
                    let tabs_id = match restored.tiles.get(root).unwrap() {
                        Tile::Container(Container::Tabs(_)) => root,
                        Tile::Container(Container::Linear(split)) => split.children[0],
                        _ => panic!("unexpected migrated root"),
                    };
                    let Tile::Container(Container::Tabs(tabs)) =
                        restored.tiles.get(tabs_id).unwrap()
                    else {
                        panic!("expected tabs")
                    };
                    assert!(
                        matches!(restored.tiles.get(tabs.active.unwrap()), Some(Tile::Pane(view)) if *view == active_view)
                    );
                    if workspace == Workspace::IndustryTrade {
                        assert!(tree_contains(restored, View::Pantry));
                    }
                }
            }
        }
    }

    fn assert_tabs(tree: &Tree<View>, id: TileId, expected: &[View]) {
        let Some(Tile::Container(Container::Tabs(tabs))) = tree.tiles.get(id) else {
            panic!("expected tabs");
        };
        let actual: Vec<_> = tabs
            .children
            .iter()
            .map(|id| match tree.tiles.get(*id) {
                Some(Tile::Pane(view)) => *view,
                _ => panic!("expected pane"),
            })
            .collect();
        assert_eq!(actual, expected);
        assert_eq!(tabs.active, tabs.children.first().copied());
    }

    #[test]
    fn preset_shape_and_split_shares() {
        let deck = default_tree(Workspace::CommandDeck);
        assert_tabs(
            &deck,
            deck.root.unwrap(),
            &[
                View::Dashboard,
                View::Wallet,
                View::Characters,
                View::Corporation,
            ],
        );
        for (workspace, direction, fraction, main, rail) in [
            (
                Workspace::FittingHangar,
                LinearDir::Vertical,
                0.72,
                &[View::Fittings, View::Assets][..],
                View::CombatAar,
            ),
            (
                Workspace::IndustryTrade,
                LinearDir::Horizontal,
                0.70,
                &[View::Industry, View::Planets, View::Mining, View::Market][..],
                View::Pantry,
            ),
            (
                Workspace::ExplorationOps,
                LinearDir::Horizontal,
                0.72,
                &[
                    View::StarMap,
                    View::Exploration,
                    View::Skills,
                    View::Settings,
                ][..],
                View::Intel,
            ),
        ] {
            let tree = default_tree(workspace);
            let Some(Tile::Container(Container::Linear(linear))) =
                tree.tiles.get(tree.root.unwrap())
            else {
                panic!("expected split for {workspace:?}");
            };
            assert_eq!(linear.dir, direction);
            assert_eq!(linear.children.len(), 2);
            assert_tabs(&tree, linear.children[0], main);
            assert_tabs(&tree, linear.children[1], &[rail]);
            let split = linear.shares.split(&linear.children, 1.0);
            assert!((split[0] - fraction).abs() < 0.0001);
            assert!((split[1] - (1.0 - fraction)).abs() < 0.0001);
        }
    }

    #[test]
    fn manually_arranged_valid_layout_roundtrips() {
        let mut tiles = Tiles::default();
        let wallet = tiles.insert_pane(View::Wallet);
        let dashboard = tiles.insert_pane(View::Dashboard);
        let root = tiles.insert_vertical_tile(vec![wallet, dashboard]);
        let tree = Tree::new(egui::Id::unique("manual"), root, tiles);
        let original = serde_json::to_value(&tree).unwrap();
        let json =
            serialize_layouts(&[Some(tree), None, None, None], Workspace::CommandDeck).unwrap();
        let (restored, _) = restore_layouts(&json).unwrap();
        assert_eq!(
            serde_json::to_value(restored[0].as_ref().unwrap()).unwrap(),
            original
        );
    }

    #[test]
    fn presets_cover_every_view_exactly_once() {
        let mut covered: Vec<View> = Vec::new();
        for workspace in Workspace::ALL {
            let tree = default_tree(workspace);
            let mut views = tree_views(&tree);
            assert_eq!(
                views.len(),
                workspace.preset_views().len(),
                "{} preset pane count",
                workspace.label()
            );
            for view in workspace.preset_views() {
                assert!(
                    views.contains(view),
                    "{} missing {view:?}",
                    workspace.label()
                );
                assert_eq!(Workspace::for_view(*view), workspace);
            }
            covered.append(&mut views);
        }
        assert_eq!(covered.len(), View::ALL.len(), "every view covered once");
        for view in View::ALL {
            assert_eq!(
                covered.iter().filter(|v| **v == view).count(),
                1,
                "{view:?} covered exactly once"
            );
        }
    }

    #[test]
    fn corrupted_or_foreign_json_falls_back() {
        for bad in [
            "",
            "not json",
            "{}",
            r#"{"version":99,"active":"CommandDeck","trees":[null,null,null,null]}"#,
            r#"{"version":1,"active":"CommandDeck","trees":[null]}"#,
            r#"{"version":1,"active":"Nope","trees":[null,null,null,null]}"#,
        ] {
            assert!(restore_layouts(bad).is_none(), "must reject: {bad}");
        }
        // The documented fallback itself always exists.
        for workspace in Workspace::ALL {
            assert!(!tree_views(&default_tree(workspace)).is_empty());
        }
    }

    #[test]
    fn layout_roundtrip_preserves_panes_and_active() {
        let trees: [Option<Tree<View>>; 4] = [
            Some(default_tree(Workspace::CommandDeck)),
            None,
            Some(default_tree(Workspace::IndustryTrade)),
            None,
        ];
        let json = serialize_layouts(&trees, Workspace::IndustryTrade).expect("serialize");
        let (restored, active) = restore_layouts(&json).expect("restore");
        assert_eq!(active, Workspace::IndustryTrade);
        assert!(restored[1].is_none() && restored[3].is_none());
        let deck = restored[0].as_ref().expect("deck restored");
        for view in Workspace::CommandDeck.preset_views() {
            assert!(tree_contains(deck, *view));
        }
    }

    #[test]
    fn foreign_or_duplicate_panes_fall_back_per_workspace() {
        // A Command Deck tree smuggling a Fittings pane
        // (plus a duplicate Dashboard) must reset to the
        // preset while a valid sibling restores untouched.
        let mut tiles = Tiles::default();
        let first = tiles.insert_pane(View::Dashboard);
        let duplicate = tiles.insert_pane(View::Dashboard);
        let foreign_pane = tiles.insert_pane(View::Fittings);
        let root = tiles.insert_tab_tile(vec![first, duplicate, foreign_pane]);
        let foreign = Tree::new(egui::Id::unique("foreign"), root, tiles);
        let trees: [Option<Tree<View>>; 4] = [
            Some(foreign),
            Some(default_tree(Workspace::FittingHangar)),
            None,
            None,
        ];
        let json = serialize_layouts(&trees, Workspace::CommandDeck).expect("serialize");
        let (restored, _) = restore_layouts(&json).expect("restore");
        let deck = restored[0].as_ref().expect("deck reset to preset");
        for view in Workspace::CommandDeck.preset_views() {
            assert!(tree_contains(deck, *view));
        }
        assert!(!tree_contains(deck, View::Fittings));
        assert!(restored[1].is_some(), "valid sibling restored");
    }

    #[test]
    fn layout_write_is_debounced_off_drag_frames() {
        use std::time::Duration;
        assert!(!layout_write_due(true, false, None), "never mid-drag");
        assert!(
            !layout_write_due(true, true, None),
            "down wins over release flag"
        );
        assert!(layout_write_due(false, true, None), "release edge writes");
        assert!(!layout_write_due(false, false, None), "no pending change");
        assert!(
            !layout_write_due(false, false, Some(Duration::from_millis(300))),
            "still settling"
        );
        assert!(
            layout_write_due(false, false, Some(Duration::from_secs(1))),
            "settled change writes"
        );
    }

    #[test]
    fn demo_never_persists_layout() {
        assert!(!should_persist_layout(true));
        assert!(should_persist_layout(false));
    }
}
