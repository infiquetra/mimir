//! What the demo pilots read for today's plan: fictional pilots on a small
//! part of the real public Jita and Dodixie market of 10 March 2025.
use std::sync::OnceLock;

use crate::app::daily_plan::Readings;

pub fn readings() -> &'static Readings {
    static READINGS: OnceLock<Readings> = OnceLock::new();
    READINGS.get_or_init(|| {
        serde_json::from_str(include_str!("../../assets/demo/daily_plan.json")).unwrap_or_else(
            |_| {
                tracing::warn!("[DEMO] daily plan sample unreadable");
                Readings::default()
            },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sample_pilots_hold_what_the_demo_wallets_show() {
        let wallets: serde_json::Value =
            serde_json::from_str(include_str!("../../assets/demo/wallet.json")).unwrap();
        assert_eq!(readings().pilots.len(), 2);
        for pilot in &readings().pilots {
            let shown = wallets[pilot.id.to_string()]["balance"].as_f64();
            assert_eq!(pilot.cash, shown, "{}", pilot.name);
        }
    }
}
