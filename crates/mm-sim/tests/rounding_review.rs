//! Economic wealth must include the exact residuals carried by the ledger.
//! The expected amounts below are direct rational arithmetic, independent of
//! the simulator's fee rounding and ledger aggregation.
use mm_sim::{
    accounting::{Account, ContractSpec, FeeRates, Liquidity},
    book::{Book, Side},
};

#[test]
fn repeated_sub_atom_fees_and_rebates_are_not_lost_from_wealth() {
    for rate in [1, -1] {
        let mut account = Account::new(
            ContractSpec::usdc_linear(),
            FeeRates {
                maker_millibp: rate,
                taker_millibp: 0,
            },
            0,
        )
        .unwrap();
        for _ in 0..50 {
            account
                .fill(Side::Bid, 100_000, 1, Liquidity::Maker)
                .unwrap();
            account
                .fill(Side::Ask, 100_000, 1, Liquidity::Maker)
                .unwrap();
        }
        // Each notional is 1 USDC = 1e6 atoms; rate=1/1e7 costs 0.1
        // atom per fill. One hundred fills cost exactly ten atoms.
        assert_eq!(account.cash(), 0);
        assert_eq!(account.position_lots(), 0);
        assert_eq!(
            account.executable_wealth(&Book::new()).unwrap(),
            -10 * i128::from(rate)
        );
    }
}

#[test]
fn repeated_sub_atom_funding_is_not_lost_from_resolved_wealth() {
    let mut account = Account::new(
        ContractSpec::usdc_linear(),
        FeeRates::binance_usdc_perpetual(0),
        0,
    )
    .unwrap();
    account
        .fill(Side::Bid, 100_000, 1, Liquidity::Maker)
        .unwrap();
    for i in 0..100 {
        account
            .funding(&format!("funding-{i}"), 100_000, 1)
            .unwrap();
    }
    account
        .fill(Side::Ask, 100_000, 1, Liquidity::Maker)
        .unwrap();
    // The constant one-lot long pays 0.1 atom on each settlement.
    assert_eq!(account.cash(), 0);
    assert_eq!(account.executable_wealth(&Book::new()).unwrap(), -10);
}
