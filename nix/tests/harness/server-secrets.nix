/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{
  environment.etc = {
    "gradient/secrets/jwt" = {
      mode = "0600";
      text = "b68a8eaa8ebcff23ebaba1bd74ecb8a2eb7ba959570ff8842f148207524c7b8d731d7a1998584105e951599221f9dcd20e41223be17275ca70ab6f7e6ecafa8d4";
    };

    "gradient/secrets/crypt" = {
      mode = "0600";
      text = "aW52YWxpZC1pbnZhbGlkLWludmFsaWQK";
    };
  };

  services.gradient.secrets = {
    jwtFile = "/etc/gradient/secrets/jwt";
    cryptFile = "/etc/gradient/secrets/crypt";
  };
}
