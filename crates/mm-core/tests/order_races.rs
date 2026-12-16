use mm_core::orders::{Order, Pending, exposure};

#[test]
fn either_fill_order_preserves_unconfirmed_cancel_liability() -> mm_core::Result<()> {
    for first in [0, 1] {
        let mut orders = [Order::new(1, 10)?, Order::new(-1, 10)?];
        for order in &mut orders {
            order.reconcile(10, 0, false)?;
            order.begin(Pending::Cancel)?;
            order.timeout();
        }
        let mut position = 0;
        for i in [first, 1 - first] {
            position += orders[i].fill(10 + i as u64, 4)?;
            assert_eq!(orders[i].fill(10 + i as u64, 4)?, 0);
            assert_eq!(orders[i].pending, Pending::UnknownCancel);
            assert!(orders[i].begin(Pending::Cancel).is_err());
            assert_eq!(
                exposure(position, &orders)?,
                (orders[0].filled - 10, 10 - orders[1].filled)
            );
        }
        orders[0].reconcile(10, 4, true)?;
        orders[1].reject_command()?;
        assert_eq!(exposure(position, &orders)?, (-6, 0));
        position += orders[1].fill(12, 6)?;
        orders[1].close_if_filled();
        assert_eq!(exposure(position, &orders)?, (-6, -6));
    }
    Ok(())
}

#[test]
fn unknown_amend_keeps_larger_reachable_quantity() -> mm_core::Result<()> {
    let mut order = Order::new(1, 10)?;
    order.reconcile(10, 0, false)?;
    order.begin(Pending::Amend { new_total: 15 })?;
    order.timeout();
    order.fill(1, 10)?;
    order.close_if_filled();
    assert_eq!(order.remaining_bound(), 5);
    assert!(order.reconcile(15, 11, false).is_err());
    order.reconcile(15, 10, false)?;
    assert_eq!(order.remaining_bound(), 5);
    Ok(())
}
