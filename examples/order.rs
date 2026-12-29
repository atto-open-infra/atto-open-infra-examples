//! Run with cargo run --example order. Local transport and a simulated
//! payment receiver. No real payments or external provider calls.
use atto_discovery::Directory;
use atto_placement::{select, Node, Request};
use atto_router::{send, Delivery, Message};
use atto_storage_sqlite::{cas::SqliteCas, messaging::Receipt, Store};
use quorum_fencing::authority;
use std::collections::BTreeSet;
fn exercise() {
    let root = tempfile::tempdir().unwrap();
    let mut control = SqliteCas::open(root.path().join("authority.db")).unwrap();
    let mut sender = Store::open(root.path().join("orders.db")).unwrap();
    let mut sink = Store::open(root.path().join("payments.db")).unwrap();
    let hosts = ["north", "east", "west"].map(|zone| Node {
        id: zone.into(),
        zone: zone.into(),
        ready: true,
        tenants: BTreeSet::from(["shop".into()]),
        capabilities: BTreeSet::from(["sqlite".into()]),
        free_memory: 1024,
        free_cpu: 2,
        load_per_mille: 20,
    });
    let placement = select(
        &hosts,
        &Request {
            tenant: "shop".into(),
            capabilities: BTreeSet::from(["sqlite".into()]),
            memory: 256,
            cpu: 1,
            replicas: 3,
        },
    )
    .unwrap();
    let actor = "shop/payment-42";
    let old = authority::create(&mut control, actor, &placement[0], vec![]).unwrap();
    let mut directory = Directory::new(8).unwrap();
    directory.refresh(&control, actor).unwrap();
    let order = sender.acquire("shop/order-42").unwrap();
    sender
        .apply_message(
            "shop/order-42",
            order.epoch,
            0,
            "charge-42",
            b"submit",
            b"awaiting",
            b"USD 500",
        )
        .unwrap();
    let next = authority::transfer(&mut control, actor, &old.guard(), &placement[1]).unwrap();
    let payment = sink.acquire(actor).unwrap();
    let mut attempts = 0;
    for pass in 0..2 {
        let pending = sender
            .pending_messages("shop/order-42", order.epoch, 1)
            .unwrap();
        let effect = &pending[0];
        let message = Message {
            actor,
            id: &effect.message,
            payload: &effect.payload,
        };
        let result = send(&mut directory, &control, &message, |route, msg| {
            attempts += 1;
            let current = authority::read(&control, actor).unwrap();
            if current.owner != route.owner || current.epoch != route.epoch {
                return Delivery::RejectedStale;
            }
            assert_eq!(current.guard(), next.guard());
            let receipt = sink
                .apply_message(
                    actor,
                    payment.epoch,
                    0,
                    msg.id,
                    msg.payload,
                    b"paid",
                    b"receipt",
                )
                .unwrap();
            match pass {
                0 => {
                    assert_eq!(receipt, Receipt::Applied(1));
                    Delivery::Unknown
                }
                _ => {
                    assert_eq!(receipt, Receipt::Duplicate(1));
                    Delivery::Accepted
                }
            }
        });
        if pass == 0 {
            assert_eq!(result, Err(atto_router::Error::Unknown));
            drop(sender);
            drop(sink);
            sender = Store::open(root.path().join("orders.db")).unwrap();
            sink = Store::open(root.path().join("payments.db")).unwrap();
        } else {
            result.unwrap();
            sender
                .acknowledge_message("shop/order-42", order.epoch, message.id)
                .unwrap();
        }
    }
    assert_eq!(attempts, 3);
    assert_eq!(sink.load(actor).unwrap().unwrap().revision, 1);
    assert!(sender
        .pending_messages("shop/order-42", order.epoch, 1)
        .unwrap()
        .is_empty());
    println!("One stale route, one lost reply, one committed payment effect.");
}
fn main() {
    exercise()
}
#[test]
fn routed_order_after_lost_ack() {
    exercise()
}
