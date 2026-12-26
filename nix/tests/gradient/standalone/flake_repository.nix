/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */
{
  outputs = { self, ... }: {
    packages."@system@" = let
      mk = name: deps: builtins.derivation {
        inherit name;
        system = "@system@";
        builder = "/bin/sh";
        args = [ "-c" "echo ${toString deps} ${name} > $out" ];
      };
      base = mk "base" [ ];
      left = mk "left" [ base ];
      right = mk "right" [ base ];
      ifd = builtins.derivation {
        name = "ifd";
        system = "@system@";
        builder = "/bin/sh";
        args = [ "-c" "echo '\"imported\"' > $out" ];
      };
      git-hashed = builtins.derivation {
        name = "git-hashed";
        system = "@system@";
        builder = "/bin/sh";
        args = [ "-c" "echo git > $out" ];
        outputHashMode = "git";
        outputHashAlgo = "sha1";
        outputHash = "5664e303b5dc2e9ef8e14a0845d9486ec1920afd";
      };
    in {
      inherit base left right git-hashed;
      top = mk "top" [ left right git-hashed ];
      imported = mk (import ifd) [ base ];
    };
  };
}
