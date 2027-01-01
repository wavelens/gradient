# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only


def start(runner, workflow):
    guest.succeed("git -C /work switch --quiet --detach")
    return guest.execute(
        "cd /work && setpriv --reuid gradient --regid gradient --clear-groups "
        "env HOME=/home/gradient GRADIENT_SECRET_DEPLOY_TOKEN='/pa$HOME$$word' "
        f"{commands[runner][workflow]} 2>&1",
        timeout=300,
    )


def check_success(runner, workflow):
    with subtest(f"{runner}: {workflow} succeeds"):
        status, output = start(runner, workflow)
        assert status == 0, output


def check_failure(runner, workflow, message):
    with subtest(f"{runner}: {workflow} fails"):
        status, output = start(runner, workflow)
        assert status != 0 and message in output, output


guest.wait_for_unit("multi-user.target")
guest.succeed(
    "mkfs.ext4 -q /dev/vdb",
    "mkdir /work && mount /dev/vdb /work",
    f"cp -r {actions_directory} /work/actions && cp -r {gitlab_directory} /work/gitlab",
    "git config --system safe.directory '*'",
    "git -C /work init --quiet --initial-branch main",
    "git -C /work add --all",
    "git -C /work -c user.name=test -c user.email=test@example.org commit --quiet --message test",
    "git -C /work switch --quiet --detach",
    "git -C /work branch --quiet --delete --force main",
    "chown -R gradient:gradient /work",
    "/etc/gradient/pre-script",
    f"docker load < {container_image}",
)
assert "/dev/vdb" in guest.succeed("findmnt --noheadings --output SOURCE --target /var/lib/docker/")

for runner, no_job_message in [("forgejo", "No job in"), ("gitea", "No job in"), ("github", "Could not find any stages")]:
    check_success(runner, "actions/secret-branch-check.yml")
    check_failure(runner, "actions/failing-step-workflow.yml", "failing step")
    check_failure(runner, "actions/pull-request-only.yml", no_job_message)

check_failure("github", "actions/runs-on-no-image.yml", "no container image")

check_success("gitlab", "gitlab/secret-branch-check.yml")
check_failure("gitlab", "gitlab/failing-job.yml", "failing step")
check_failure("gitlab", "gitlab/unsupported-only-keyword.yml", "only or except appear")
for workflow in ["all-jobs-excluded", "manual-job-only"]:
    check_failure("gitlab", f"gitlab/{workflow}.yml", "No job in")
