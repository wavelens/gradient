-- SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
--
-- SPDX-License-Identifier: AGPL-3.0-only

BEGIN;

CREATE TEMP TABLE build ON COMMIT DROP AS
SELECT
  task.id AS task,
  task.project,
  cache.id AS cache,
  gen_random_uuid() AS commit,
  gen_random_uuid() AS evaluation,
  gen_random_uuid() AS sbom_evaluation,
  gen_random_uuid() AS entry_point,
  gen_random_uuid() AS derivation,
  gen_random_uuid() AS derivation_build,
  gen_random_uuid() AS cached_path,
  repeat('b', 32) AS store_hash,
  now() AT TIME ZONE 'UTC' AS finished_at
FROM task
JOIN project ON project.id = task.project AND project.name = 'stateproject'
JOIN cache ON cache.name = 'statecache'
WHERE task.name = 'statetask';

INSERT INTO "commit" (id, message, hash, author_name, project)
SELECT commit, 'Release the gateway', decode(repeat('ab', 20), 'hex'), 'Ada Example', project FROM build;

INSERT INTO evaluation (id, task, repository, "commit", wildcard, status, created_at, updated_at, branch, kind, only_evaluate, finished_at, named_shared_builds)
SELECT evaluation, task, 'https://git.example.com/acme/gateway', commit, 'packages.x86_64-linux.*', 5, finished_at, finished_at, 'refs/tags/v1.0.0', 0, false, finished_at, 1 FROM build;

INSERT INTO derivation (id, created_at, architecture, hash, name, pname)
SELECT derivation, finished_at, 'x86_64-linux', repeat('d', 32), 'gateway-1.0.0', 'gateway' FROM build;

INSERT INTO derivation_build (id, derivation, status, created_at, updated_at)
SELECT derivation_build, derivation, 3, finished_at, finished_at FROM build;

INSERT INTO build_job (id, evaluation, derivation, derivation_build, created_at, status_at_evaluation_end)
SELECT gen_random_uuid(), evaluation, derivation, derivation_build, finished_at, 3 FROM build;

INSERT INTO entry_point (id, task, evaluation, created_at, eval, derivation)
SELECT entry_point, task, evaluation, finished_at, 'packages.x86_64-linux.gateway', derivation FROM build;

INSERT INTO evaluation (id, task, repository, "commit", wildcard, status, created_at, updated_at, branch, kind, previous, only_evaluate, finished_at)
SELECT sbom_evaluation, task, 'https://git.example.com/acme/gateway', commit, 'packages.x86_64-linux.*', 5, finished_at, finished_at, 'refs/tags/v1.0.0', 5, evaluation, false, finished_at FROM build;

INSERT INTO sbom_evaluation_entry_point (evaluation, entry_point)
SELECT sbom_evaluation, entry_point FROM build;

INSERT INTO cached_path (id, hash, package, nar_size, nar_hash, created_at, nar_object_storage_key, "references", server_computed_hashes_and_sizes, server_computed_store_path)
SELECT cached_path, store_hash, 'gateway-1.0.0', 4096, 'sha256:' || repeat('0', 52), finished_at, 'browser-test/gateway', '', true, true FROM build;

INSERT INTO cached_path_signature (id, cached_path, cache, created_at, store_path_hash)
SELECT gen_random_uuid(), cached_path, cache, finished_at, store_hash FROM build;

INSERT INTO derivation_output (id, derivation, name, hash, package, created_at)
SELECT gen_random_uuid(), derivation, 'out', store_hash, 'gateway-1.0.0', finished_at FROM build;

INSERT INTO sbom_file_pattern_read (cached_path, pattern, read_stopped_at_size_limit)
SELECT cached_path, :'built_in_patterns_marker', false FROM build;

INSERT INTO nar_extra_hash (cached_path, algorithm, digest)
SELECT cached_path, algorithm, repeat('0', length) FROM build, (VALUES (0, 64), (1, 128), (2, 32), (3, 40), (4, 96)) AS hash (algorithm, length);

INSERT INTO nar_file_hash_complete (cached_path, algorithm)
SELECT cached_path, algorithm FROM build, generate_series(0, 4) AS algorithm;

INSERT INTO derivation_read_state (project, derivation, readable, last_read_result_at)
SELECT project, derivation, true, finished_at FROM build;

INSERT INTO project_derivation_meta (project, derivation, homepage, source_urls, purls)
SELECT project, derivation, 'https://gateway.example.com', '{https://gateway.example.com/gateway-1.0.0.tar.gz}', '{}' FROM build;

COMMIT;
