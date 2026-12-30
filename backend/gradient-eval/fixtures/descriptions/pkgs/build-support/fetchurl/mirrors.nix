/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{
  hashedMirrors = throw "removed";
  example = [
    "http://insecure.example.com/"
    "https://first.example.com/files/"
    "https://second.example.com/"
  ];
  broken = 1 + "x";
  withoutSlash = [ "https://slash.example.com/files" ];
  insecure = [ "http://insecure.example.com/" "ftp://insecure.example.com/" ];
}
