/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

pub mod database;
pub mod ids;
pub mod mock;
pub mod rows;
pub mod shape;
pub mod store_path_content_variants;

pub const TEST_PGP_PUBLIC_KEY: &str = "-----BEGIN PGP PUBLIC KEY BLOCK-----

mDMEazRsVBYJKwYBBAHaRw8BAQdA1yXk+5PJbzRrAGbDkaVQPrChe4dg3dqFi2Y9
PDoiDXK0JUFjbWUgU2VjdXJpdHkgPHNlY3VyaXR5QGFjbWUuZXhhbXBsZT6IkAQT
FgoAOBYhBOak1/VwUXMgcbO1OJ9oXtHKN44CBQJrNGxUAhsDBQsJCAcCBhUKCQgL
AgQWAgMBAh4BAheAAAoJEJ9oXtHKN44CLnABAKrnMJQlr5hhaVS0NKlw0OCJ3QX5
sVm2I5HzFm+NucwQAQDXJZp04R41eHRRl367tnGqppPh+ISrpXeH+mjxJqIKC7g4
BGs0bFQSCisGAQQBl1UBBQEBB0CVT7bB/NYUt9EI1h0EYcCokfVphYnA/hnHagW8
pHoCCwMBCAeIeAQYFgoAIBYhBOak1/VwUXMgcbO1OJ9oXtHKN44CBQJrNGxUAhsM
AAoJEJ9oXtHKN44CVKgBALxNYDYUI4SH6737wNx60ffxKIoR9bMRzhptkbt3/Fq8
AP4o9rGQzkdoUw9YqWWpvw0pFQV1lrdDmAUTAn1zG6bdCQ==
=bIRd
-----END PGP PUBLIC KEY BLOCK-----";

pub fn test_date() -> chrono::NaiveDateTime {
    chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
}
