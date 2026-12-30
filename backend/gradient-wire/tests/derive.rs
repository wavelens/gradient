/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use bytes::Bytes;
use gradient_wire::codec::{DecodeError, EncodeError, Proto, from_bytes, to_bytes};

#[derive(Proto, Debug, Clone, PartialEq, Default)]
struct Offer {
    id: String,
    #[proto(28, default)]
    features: Vec<String>,
}

#[derive(Proto, Debug, Clone, PartialEq)]
struct Pinned {
    id: String,
    #[proto(29)]
    system: String,
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
struct Holder {
    #[proto(28, default)]
    pinned: Option<Pinned>,
}

#[derive(Proto, Debug, Clone, PartialEq)]
#[proto(oldest = 27)]
enum Message {
    Hello {
        id: String,
    },
    Ping,
    Wrapped(Offer),
    #[proto(28)]
    Bye {
        reason: String,
    },
}

#[derive(Proto, Debug, Clone, PartialEq)]
#[proto(oldest = 27)]
enum Grown {
    Hello,
    #[proto(28)]
    Later {
        #[proto(28)]
        detail: String,
    },
}

#[derive(Proto, Debug, Clone, PartialEq)]
#[proto(oldest = 27)]
enum Refusal {
    Generic {
        reason: String,
    },
    #[proto(28, fallback = Generic)]
    Full {
        reason: String,
    },
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
#[proto(removed(28, Option<f32>))]
struct Trimmed {
    id: String,
    #[proto(28, default)]
    upload: Option<f32>,
}

#[derive(Proto, Debug, Clone, PartialEq)]
#[proto(removed(28..30, Option<u32>))]
struct RemovedAfterTwoVersions {
    id: String,
    #[proto(30, default)]
    added_later: bool,
}

#[derive(Proto, Debug, Clone, PartialEq, Default)]
struct BeforeTrim {
    id: String,
    peak: Option<f32>,
}

#[derive(Proto, Debug, Clone, PartialEq)]
#[proto(oldest = 27)]
enum Heartbeat {
    #[proto(removed(28, Option<f32>))]
    Load {
        cpu: u32,
        #[proto(28, default)]
        upload: Option<f32>,
    },
}

#[derive(Proto, Debug, Clone, PartialEq)]
#[proto(oldest = 27)]
enum HeartbeatBeforeTrim {
    Load { cpu: u32, peak: Option<f32> },
}

#[derive(Proto, Debug, Clone, PartialEq)]
#[proto(oldest = 27)]
enum HeartbeatAfterTrim {
    Load { cpu: u32, upload: Option<f32> },
}

#[derive(Proto, Debug, Clone, PartialEq)]
#[proto(oldest = 27)]
enum Replaced {
    Kept,
    #[proto(removed(28))]
    Old {
        url: String,
    },
    #[proto(28)]
    New {
        urls: Vec<String>,
    },
}

#[derive(Proto, Debug, Clone, PartialEq)]
struct JobIdAssignmentIdWireShapeTest {
    job_id: String,
    assignment_id: String,
}

#[derive(Proto, Debug, Clone, PartialEq)]
struct SwappedFieldOrderFixture {
    assignment_id: String,
    job_id: String,
}

fn at<T: Proto>(value: &T, version: u16) -> Bytes {
    to_bytes(value, version).expect("encodes")
}

fn shape<T: Proto>(version: u16) -> String {
    let mut out = String::new();
    T::describe(version, &mut out);
    out
}

#[test]
fn a_removed_field_keeps_its_place_for_older_peers_only() {
    let trimmed = Trimmed {
        id: "j".into(),
        upload: Some(8.0),
    };
    let unset = BeforeTrim {
        id: "j".into(),
        peak: None,
    };
    assert_eq!(at(&trimmed, 27), at(&unset, 27));
    assert_eq!(shape::<Trimmed>(27), "{id:str,opt<f32>}");
    assert_eq!(shape::<BeforeTrim>(27), "{id:str,peak:opt<f32>}");

    let sent_by_old_peer = BeforeTrim {
        peak: Some(3.0),
        ..unset
    };
    assert_eq!(
        from_bytes::<Trimmed>(at(&sent_by_old_peer, 27), 27),
        Ok(Trimmed {
            id: "j".into(),
            upload: None,
        })
    );
    assert_eq!(from_bytes::<Trimmed>(at(&trimmed, 28), 28), Ok(trimmed));
    assert_eq!((Trimmed::OLDEST, Trimmed::NEWEST), (0, 28));
}

#[test]
fn a_variant_drops_a_removed_field_from_the_version_that_removed_it() {
    assert_eq!(shape::<Heartbeat>(27), "[0:Load{cpu:u32,opt<f32>}]");
    assert_eq!(shape::<Heartbeat>(28), shape::<HeartbeatAfterTrim>(28));

    let load = Heartbeat::Load {
        cpu: 4,
        upload: Some(8.0),
    };
    assert_eq!(
        at(&load, 27),
        at(&HeartbeatBeforeTrim::Load { cpu: 4, peak: None }, 27)
    );
    assert_eq!(from_bytes::<Heartbeat>(at(&load, 28), 28), Ok(load));
}

#[test]
fn a_field_newer_than_the_peer_is_left_out_and_read_as_its_default() {
    let offer = Offer {
        id: "j".into(),
        features: vec!["kvm".into()],
    };
    let old = from_bytes::<Offer>(at(&offer, 27), 27).expect("decodes");
    assert_eq!(
        old,
        Offer {
            id: "j".into(),
            ..Default::default()
        }
    );
    assert_eq!(from_bytes::<Offer>(at(&offer, 28), 28), Ok(offer));
}

#[test]
fn a_required_field_raises_the_oldest_version() {
    assert_eq!((Offer::OLDEST, Offer::NEWEST), (0, 28));
    assert_eq!((Pinned::OLDEST, Pinned::NEWEST), (29, 29));
}

#[test]
fn a_default_field_holding_a_newer_type_raises_the_oldest_version() {
    assert_eq!(Holder::OLDEST, 29);
}

#[test]
fn the_enum_range_spans_its_oldest_attribute_and_newest_variant() {
    assert_eq!((Message::OLDEST, Message::NEWEST), (27, 28));
}

#[test]
fn a_field_as_new_as_its_variant_keeps_the_oldest_version() {
    assert_eq!((Grown::OLDEST, Grown::NEWEST), (27, 28));
}

#[test]
fn every_variant_round_trips() {
    for message in [
        Message::Hello { id: "w".into() },
        Message::Ping,
        Message::Wrapped(Offer::default()),
        Message::Bye {
            reason: "done".into(),
        },
    ] {
        assert_eq!(from_bytes::<Message>(at(&message, 28), 28), Ok(message));
    }
}

#[test]
fn a_variant_newer_than_the_peer_is_refused_on_send() {
    let bye = Message::Bye {
        reason: "done".into(),
    };
    assert_eq!(
        to_bytes(&bye, 27),
        Err(EncodeError::NewerThanPeer {
            variant: "Bye",
            since: 28,
            version: 27
        })
    );
}

#[test]
fn a_variant_with_a_fallback_is_sent_as_that_fallback_to_an_older_peer() {
    let full = Refusal::Full {
        reason: "no space".into(),
    };
    assert_eq!(
        from_bytes::<Refusal>(at(&full, 27), 27),
        Ok(Refusal::Generic {
            reason: "no space".into()
        })
    );
    assert_eq!(from_bytes::<Refusal>(at(&full, 28), 28), Ok(full));
}

#[test]
fn a_variant_newer_than_the_agreed_version_is_rejected_on_receive() {
    let bytes = at(&Message::Bye { reason: "x".into() }, 28);
    assert!(matches!(
        from_bytes::<Message>(bytes, 27),
        Err(DecodeError::UnknownVariant {
            tag: 3,
            version: 27,
            ..
        })
    ));
}

#[test]
fn message_wire_shape_lists_names_and_omits_items_newer_than_peer_version() {
    assert_eq!(
        shape::<Message>(27),
        "[0:Hello{id:str},1:Ping{},2:Wrapped{{id:str}}]"
    );
    assert_eq!(
        shape::<Message>(28),
        "[0:Hello{id:str},1:Ping{},2:Wrapped{{id:str,features:seq<str>}},3:Bye{reason:str}]"
    );
}

#[test]
fn swapped_same_typed_fields_produce_different_wire_shape_descriptions() {
    let ids = |job: &str, assignment: &str| JobIdAssignmentIdWireShapeTest {
        job_id: job.into(),
        assignment_id: assignment.into(),
    };
    let swapped = SwappedFieldOrderFixture {
        assignment_id: "a".into(),
        job_id: "j".into(),
    };
    assert_eq!(at(&ids("a", "j"), 41), at(&swapped, 41));
    assert_ne!(
        shape::<JobIdAssignmentIdWireShapeTest>(41),
        shape::<SwappedFieldOrderFixture>(41)
    );
}

#[test]
fn a_removed_variant_stays_for_older_peers_only() {
    let old = Replaced::Old { url: "u".into() };
    assert_eq!(from_bytes::<Replaced>(at(&old, 27), 27), Ok(old.clone()));
    assert_eq!(shape::<Replaced>(27), "[0:Kept{},1:Old{url:str}]");
    assert_eq!(shape::<Replaced>(28), "[0:Kept{},2:New{urls:seq<str>}]");
    assert_eq!((Replaced::OLDEST, Replaced::NEWEST), (27, 28));
    assert_eq!(
        to_bytes(&old, 28),
        Err(EncodeError::RemovedForPeer {
            variant: "Old",
            until: 28,
            version: 28
        })
    );
    assert!(matches!(
        from_bytes::<Replaced>(at(&old, 27), 28),
        Err(DecodeError::UnknownVariant {
            tag: 1,
            version: 28,
            ..
        })
    ));
}

#[test]
fn the_encoded_size_is_the_length_of_the_encoded_bytes_at_every_version() {
    fn same<T: Proto>(value: &T) {
        for version in 26..=30 {
            assert_eq!(
                value.encoded_size(version),
                to_bytes(value, version).map(|bytes| bytes.len()),
                "version {version}"
            );
        }
    }
    same(&Offer {
        id: "offer".into(),
        features: vec!["kvm".into(), "big-parallel".into()],
    });
    same(&Holder {
        pinned: Some(Pinned {
            id: "p".repeat(200),
            system: "x86_64-linux".into(),
        }),
    });
    same(&Trimmed {
        id: "t".into(),
        upload: Some(1.5),
    });
    same(&Message::Wrapped(Offer::default()));
    same(&Refusal::Full { reason: "r".into() });
    same(&Replaced::Old { url: "u".into() });
    same(&vec![vec![7u8; 300], Vec::new()]);
}

#[test]
fn a_field_added_and_removed_again_is_only_sent_between_both_versions() {
    let value = RemovedAfterTwoVersions {
        id: "a".into(),
        added_later: false,
    };

    for (version, expected) in [
        (27, "{id:str}"),
        (28, "{id:str,opt<u32>}"),
        (29, "{id:str,opt<u32>}"),
        (30, "{id:str,added_later:bool}"),
    ] {
        assert_eq!(shape::<RemovedAfterTwoVersions>(version), expected);
        assert_eq!(
            from_bytes::<RemovedAfterTwoVersions>(at(&value, version), version),
            Ok(value.clone()),
            "version {version}"
        );
        assert_eq!(
            value.encoded_size(version).unwrap(),
            at(&value, version).len(),
            "version {version}"
        );
    }
}
