/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::time::{Duration, Instant};

use proptest::prelude::*;

use super::*;

const LONG_CHAIN: usize = 50_000;

fn mixed_input() -> MergeSbomInput {
    let glibc = complete("glibc", "2.42");
    let ring = |license: &str| LockFilePackage {
        license: Some(license.into()),
        ..entry_with_dependencies("ring", &["cc"])
    };
    let cc = entry_with_dependencies("cc", &[]);
    let service = config_output("unit-gateway").uses(&[&glibc]);
    let script = config_output("start").files([program("bin/start")]);
    let gateway = facts("gateway", "2.4.0")
        .license_file("src/LICENSE", "ISC", 0.97)
        .files([compiled("bin/gateway", "rustc 1.99.1")])
        .uses(&[&glibc, &service, &script])
        .lock(
            "src/custom.lock",
            "a",
            Ok(listed([ring("ISC"), cc.clone()])),
        )
        .lock("src/other.lock", "b", Err(UnreadLockFileReason::NoReader));
    let worker = facts("worker", "2.4.0")
        .license_file("src/LICENSE", "ISC", 0.97)
        .uses(&[&glibc])
        .lock("src/custom.lock", "c", Ok(listed([cc, ring("MIT")])))
        .lock("src/copy.lock", "b", Err(UnreadLockFileReason::NoReader));
    let mut input = release_input([gateway, worker, service, script, glibc]);
    input.unavailable_paths = [store_path("worker-2.4.0-source")].into();
    input
}

fn merge_three_times_shortest_time(input: &MergeSbomInput) -> (BillOfMaterials, Duration) {
    let merges = (0..3).map(|_| {
        let started = Instant::now();
        let bom = merge(input);
        (bom, started.elapsed())
    });
    merges
        .min_by_key(|(_, elapsed)| *elapsed)
        .expect("three merges ran")
}

proptest! {
    #[test]
    fn output_order_does_not_depend_on_input_order(
        (derivations, lock_packages) in {
            let input = mixed_input();
            (
                Just(input.derivations).prop_shuffle(),
                Just(input.lock_packages).prop_shuffle(),
            )
        }
    ) {
        let shuffled = MergeSbomInput {
            derivations,
            lock_packages,
            ..mixed_input()
        };
        prop_assert_eq!(merge(&shuffled), merge(&mixed_input()));
    }

    #[test]
    fn odd_text_never_stops_the_merge(
        texts in proptest::collection::vec("[\\PC/@:!#%.-]{0,12}", 12),
        value in prop_oneof![Just(json!(null)), Just(json!([[]])), "\\PC{0,8}".prop_map(|text| json!(text))],
    ) {
        let odd = |index: usize| texts[index].clone();
        let mut package = facts(&odd(0), &odd(1)).change(|facts| {
            facts.store_path = odd(2);
            facts.drv_path = Some(odd(3));
            facts.homepage = Some(odd(4));
            facts.source_urls = vec![odd(5), format!("https://{}", odd(6))];
            facts.purls = vec![format!("pkg:{}", odd(7))];
            facts.references = vec![odd(8)];
            facts.skipped_files = vec![odd(9)];
            facts.linked_libraries = vec![odd(10)];
            facts.files = vec![program(&odd(11)), compiled(&odd(1), &odd(2))];
        });
        let strange = LockFilePackage {
            ecosystem: Some(odd(3)),
            author: Some(odd(4)),
            repository: Some(format!("https://{}", odd(5))),
            license: Some(odd(6)),
            dependencies: vec![odd(0), odd(7)],
            ..entry(&odd(0), &odd(1))
        };
        package = package.lock(&odd(8), &odd(9), Ok(listed([strange.clone(), strange])));
        let input = input_with(package);
        let key = merge(&input).packages.first().map(|p| p.answer_key.clone());
        let answers: Vec<_> = [AnswerField::License, AnswerField::Version, AnswerField::Creator]
            .into_iter()
            .map(|field| value_answer(key.as_deref().unwrap_or_default(), field, value.clone()))
            .collect();
        merge_with(&input, &answers);
    }
}

#[test]
fn a_long_chain_and_a_circle_of_dependencies_end() {
    let packages = (0..LONG_CHAIN).map(|index| {
        let next = (index + 1) % LONG_CHAIN;
        entry_with_dependencies(&index.to_string(), &[next.to_string().as_str()])
    });
    let input =
        input_with(complete("gateway", "2.4.0").lock("src/custom.lock", "a", Ok(listed(packages))));
    assert_eq!(merge(&input).packages.len(), LONG_CHAIN + 1);

    let excluded = value_answer("cargo:0", AnswerField::Included, json!(false));
    assert_eq!(merge_with(&input, &[excluded]).packages.len(), 1);
}

#[test]
fn a_long_chain_of_outputs_without_files_moves_the_last_package_up() {
    let mut last = complete("openssl", "3.5.9");
    let mut packages = Vec::new();
    for index in 0..LONG_CHAIN {
        let next = config_output(&format!("etc-{index}x")).uses(&[&last]);
        packages.push(std::mem::replace(&mut last, next));
    }
    let gateway = complete("gateway", "2.4.0").uses(&[&last]);
    packages.push(last);
    let bom = merge(&input_of(std::iter::once(gateway).chain(packages)));
    assert_eq!(bom.ids(), ["nix:gateway@2.4.0", "nix:openssl@3.5.9"]);
    assert_eq!(bom.packages[0].depends_on, ["nix:openssl@3.5.9"]);
}

#[test]
fn a_very_long_list_of_unread_lines_is_shortened() {
    let read = LockFileReadResult {
        unread_lines: (1..=100_000).collect(),
        ..Default::default()
    };
    let bom = merge(&input_with(complete("gateway", "2.4.0").lock(
        "src/custom.lock",
        "a",
        Ok(read),
    )));
    let OpenQuestionKind::FailedLockFile { error } = &bom.questions[0].kind else {
        panic!("unexpected question {:?}", bom.questions[0]);
    };
    assert!(error.len() < 200, "{error}");
}

#[test]
#[cfg_attr(debug_assertions, ignore = "the time limit is for a release build")]
fn five_thousand_packages_merge_below_500_ms() {
    let crates: Vec<_> = (0..2500)
        .map(|index| {
            let next = format!("{}", index + 1);
            entry_with_dependencies(&index.to_string(), &[next.as_str()])
        })
        .collect();
    let mut packages: Vec<FactsBuilder> = Vec::new();
    for index in 0..2500 {
        let used: Vec<&FactsBuilder> = packages.iter().rev().take(20).collect();
        let package = facts(&format!("package{index}"), "1.0")
            .license_file("src/LICENSE", "MIT", 0.97)
            .files((0..10).map(|file| program(&format!("bin/{file}"))))
            .uses(&used);
        packages.push(package);
    }
    let first = packages.remove(0);
    packages.insert(0, first.lock("src/custom.lock", "a", Ok(listed(crates))));
    let input = input_of(packages);

    let (bom, elapsed) = merge_three_times_shortest_time(&input);
    assert_eq!(bom.packages.len(), 5000);
    assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
}

#[test]
#[cfg_attr(debug_assertions, ignore = "the time limit is for a release build")]
fn programs_with_one_large_lock_file_merge_below_three_seconds() {
    let read = listed((0..20_000).map(|index| entry(&format!("crate{index}"), "1.0.0")));
    let input = input_of((0..300).map(|index| {
        complete(&format!("program{index}"), "1.0").lock("src/Cargo.lock", "a", Ok(read.clone()))
    }));

    let (bom, elapsed) = merge_three_times_shortest_time(&input);
    assert_eq!(bom.packages.len(), 20_300);
    assert_eq!(bom.package("nix:program7@1.0").depends_on.len(), 20_000);
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
}

#[test]
#[cfg_attr(debug_assertions, ignore = "the time limit is for a release build")]
fn many_lock_files_with_the_same_crates_merge_below_one_second() {
    let input = input_of((0..100).map(|program| {
        let read = listed((0..1000).map(|index| entry(&format!("crate{index}"), "1.0.0")));
        let sha256 = program.to_string();
        complete(&format!("program{program}"), "1.0").lock("src/Cargo.lock", &sha256, Ok(read))
    }));

    let (bom, elapsed) = merge_three_times_shortest_time(&input);
    assert_eq!(bom.packages.len(), 1100);
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
}
