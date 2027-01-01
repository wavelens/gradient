/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, ... }: let
  hidden_work_disk_storage_dir = "/work/.git/exec-storage";
in {
  virtualisation.docker = {
    enable = true;
    enableOnBoot = false;
  };
  systemd.sockets.docker.socketConfig.SocketGroup = lib.mkForce "gradient";

  gradient.guest.preScript = ''
    set -e
    install -d /var/lib/docker ${hidden_work_disk_storage_dir}/docker
    install -d -o gradient -g gradient /home/gradient/.cache ${hidden_work_disk_storage_dir}/cache
    mount --bind ${hidden_work_disk_storage_dir}/docker /var/lib/docker
    mount --bind ${hidden_work_disk_storage_dir}/cache /home/gradient/.cache
    # Jobs see an empty storage directory. Otherwise the workflow tool can copy Docker data into each container with the checkout.
    mount -t tmpfs -o mode=0755 tmpfs ${hidden_work_disk_storage_dir}
  '';
}
