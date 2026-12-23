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

    "gradient/secrets/admin_password" = {
      mode = "0600";
      user = "gradient";
      group = "gradient";
      text = "$argon2id$v=19$m=4096,t=3,p=1$c29tZXNhbHQxMjM0NQ$hIKBEy9SOWlnAlcwUv2PLPBdsMkKhVlCyjTxaWIK+v4";
    };

    "gradient/secrets/main_cache_key" = {
      mode = "0600";
      user = "gradient";
      group = "gradient";
      text = "22yRW7p/hxuPRWJh9pcfGH0oXPk2MFUuG0wIA1rfq1BvDbvMqzMZS+er/BE8ucbxNSG5KZ8B0ELO4TJal8mZlw==";
    };

    "gradient/secrets/project_ssh_key" = {
      mode = "0600";
      user = "gradient";
      group = "gradient";
      text = ''
        -----BEGIN OPENSSH PRIVATE KEY-----
        b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
        QyNTUxOQAAACDle/PUDDuuI9h8+ViFyHMQjqARSRhLJcYKnay7MrflOgAAAJALQNCyC0DQ
        sgAAAAtzc2gtZWQyNTUxOQAAACDle/PUDDuuI9h8+ViFyHMQjqARSRhLJcYKnay7MrflOg
        AAAEAROowXB/e8+691yZgfHOASTPVyIM2Hx7U9RpmAtUda++V789QMO64j2Hz5WIXIcxCO
        oBFJGEslxgqdrLsyt+U6AAAABm5vbmFtZQECAwQFBgc=
        -----END OPENSSH PRIVATE KEY-----
      '';
    };
  };

  services.gradient.secrets = {
    jwtFile = "/etc/gradient/secrets/jwt";
    cryptFile = "/etc/gradient/secrets/crypt";
  };
}
