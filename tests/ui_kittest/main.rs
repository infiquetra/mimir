//! Headless `egui_kittest` Tier 1 suite (card #653, ADR-013).
//!
//! Single integration target: downstream UI cards add exactly one
//! `mod <area>;` line below plus their own file beside this one,
//! reusing [`harness`] so snapshot names stay prefixed per card
//! (for example `card_653/...`, `card_642/...`).

mod harness;

mod activity_returns;
mod ai_advisor;
mod audio_spotter;
mod basket;
mod bookmap;
mod campaigns;
mod card_653;
mod chain;
mod colony_forecast;
mod combat_aar;
mod corporation;
mod coverage;
mod daily_plan;
mod deadlines;
mod demo_startup;
mod depth_validation;
mod doctrine_check;
mod duel;
mod exploration;
mod fit_training;
mod fit_variants;
mod hauling;
mod hud_and_multibox;
mod intel_overlay;
mod loss_replacement;
mod mining_hud;
mod packaged_demo;
mod pantry;
mod popouts;
mod portable_archive;
mod profile_cloner;
mod radial_fit;
mod sankey_dag;
mod saved_plan_impact;
mod scout;
mod sde_settings;
mod session;
mod session_briefing;
mod ship_numbers;
mod shopping;
mod slot_scheduler;
mod starmap;
mod trade_reconciliation;
mod wealth;
