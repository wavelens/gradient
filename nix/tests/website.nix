/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ self, pkgs, ... }: pkgs.testers.runNixOSTest {
  name = "gradient-website";

  nodes.machine = {
    imports = [ self.nixosModules.website ];
    services.gradient-website.enable = true;
    environment.systemPackages = [ pkgs.curl ];
  };

  testScript = ''
    machine.wait_for_unit("nginx.service")
    machine.wait_for_open_port(80)

    get = "curl -fsS -H 'Host: gradient.ci' http://localhost"
    machine.succeed(f"{get}/ | grep -F 'https://public.gradient.ci'")
    machine.succeed(f"{get}/de/ | grep -F 'Nix-CI für Teams'")
    machine.succeed(f"{get}/docs/ | grep -F 'https://gradient.ci/docs/'")
    machine.succeed(f"{get}/docs/mermaid.min.js > /dev/null")
    machine.succeed(f"curl -fsSI -H 'Host: gradient.ci' http://localhost/ | grep -i \"content-security-policy: default-src 'self'\"")
    machine.succeed("test -s /var/log/nginx/gradient-website/access.log")
  '';
}
