<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Gradient Website

Static website of gradient.ci: home page, imprint and privacy policy in English and German, plus the Gradient documentation under /docs/.

## Layout

- `templates/`: Jinja2 templates for pages
- `translation_strings/`: text for the home page and the shared header and footer, one file per language
- `website_docs_theme_overrides/`: overrides for MkDocs Material in the docs build: self-hosted fonts, self-hosted Mermaid script, gradient colors
- `render_website_pages.py`: render templates once per language
- `nix/packages/website.nix`: build pages and docs into one directory

## Preview

```sh
nix build .#website
python3 -m http.server -d result
```

## Deploy

The NixOS module can serve the package through nginx. The module can set a Content-Security-Policy header to block all resources from other hosts. Access logs last for 14 days.

```nix
{
  inputs.gradient.url = "github:wavelens/gradient";

  outputs = { nixpkgs, gradient, ... }: {
    nixosConfigurations.website = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        gradient.nixosModules.website
        {
          services.gradient-website = {
            enable = true;
            domain = "gradient.ci";
            enableACME = true;
          };
          security.acme = {
            acceptTerms = true;
            defaults.email = "info@wavelens.io";
          };
          networking.firewall.allowedTCPPorts = [ 80 443 ];
        }
      ];
    };
  };
}
```

Serve the result directory from any static web server without NixOS. Set the same Content-Security-Policy header. Set `/docs/404.html` as the 404 page.

We make three promises on the privacy page. We use no cookies, load no resources from other hosts and delete server logs after 14 days. Changes to the header, log rotation, or hosting require an update to the privacy page in both languages.
