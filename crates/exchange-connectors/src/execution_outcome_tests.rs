//! Shared test identity for the Binance order-response parsers
//! (`outcome::tests`). No socket, account or credential is used.
use super::*;
use crate::Environment;
use mm_core::{
    contracts::{Capabilities, Contract},
    joint::controller::Identity,
};

pub(crate) const POST: u64 = 7;

pub(crate) fn binding(venue: Venue) -> Binding {
    Binding {
        venue,
        environment: Environment::Demo,
        deployment: "offline-test-only".into(),
        contract: Contract {
            identity: Identity {
                venue: venue.name().into(),
                account: "synthetic".into(),
                instrument: "BTCUSDC".into(),
                settlement_currency: "USDC".into(),
                rules_version: 1,
                model_version: 1,
                mandate_version: 1,
            },
            limits: mm_core::rules::LimitRules {
                symbol: "BTCUSDC".into(),
                version: 1,
                units: mm_core::Units {
                    price_decimals: 1,
                    quantity_decimals: 3,
                    tick: 5,
                    lot: 1,
                },
                min_price: 5,
                max_price: 0,
                min_quantity: 1,
                max_quantity: 100000,
                min_notional_product_atoms: 0,
            },
            market_limits: None,
            multiplier_numerator: 1,
            multiplier_denominator: 1,
            money_decimals: 4,
            capabilities: Capabilities {
                post_only: true,
                cancel: true,
                amend_loses_priority: true,
                reduce_only_limit: true,
                reduce_only_market: false,
            },
            initial_margin_numerator: 1,
            initial_margin_denominator: 10,
            maintenance: vec![mm_core::risk::Bracket {
                floor: 0,
                cap: i128::MAX,
                rate_numerator: 1,
                rate_denominator: 100,
                cumulative: 0,
            }],
            exit_reserve_numerator: 1,
            exit_reserve_denominator: 100,
            fee_schedule: None,
            price_band: None,
        },
    }
}
