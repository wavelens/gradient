/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ config, lib, pkgs, ... }: let
  cfg = config.services.postgresql;
  previousPackage = pkgs.postgresql_18;
  stateDir = "/var/lib/postgresql";
  previousDataDir = "${stateDir}/${previousPackage.psqlSchema}";
  convertedDataDir = "${cfg.dataDir}.partial";
  socketOnlyServerOptions = "-c listen_addresses= -c unix_socket_directories=${stateDir}";
in {
  systemd.services."gradient-standalone-postgresql-${previousPackage.psqlSchema}-to-${cfg.package.psqlSchema}-upgrade" = {
    requiredBy = [ "postgresql.service" ];
    before = [ "postgresql.service" ];
    unitConfig.ConditionPathExists = [ "${previousDataDir}/PG_VERSION" "!${cfg.dataDir}/PG_VERSION" ];
    environment.PGCTLTIMEOUT = "3600";
    serviceConfig = {
      Type = "oneshot";
      User = "postgres";
      Group = "postgres";
      WorkingDirectory = stateDir;
    };
    script = ''
      rm -rf ${convertedDataDir}
      rm -f ${previousDataDir}/postgresql.conf
      touch ${previousDataDir}/postgresql.conf
      ${previousPackage}/bin/pg_ctl -D ${previousDataDir} -w -o "${socketOnlyServerOptions}" start
      ${previousPackage}/bin/pg_ctl -D ${previousDataDir} -w stop
      ${cfg.package}/bin/initdb -D ${convertedDataDir} -U ${cfg.superUser} ${lib.escapeShellArgs cfg.initdbArgs}
      ${cfg.package}/bin/pg_upgrade \
        --old-bindir ${previousPackage}/bin --new-bindir ${cfg.package}/bin \
        --old-datadir ${previousDataDir} --new-datadir ${convertedDataDir} \
        --username ${cfg.superUser}
      ${cfg.package}/bin/pg_ctl -D ${convertedDataDir} -w -o "${socketOnlyServerOptions}" start
      ${cfg.package}/bin/vacuumdb --host ${stateDir} --username ${cfg.superUser} --all --analyze-in-stages --missing-stats-only
      ${cfg.package}/bin/vacuumdb --host ${stateDir} --username ${cfg.superUser} --all --analyze-only
      ${cfg.package}/bin/pg_ctl -D ${convertedDataDir} -w stop
      mv -T ${convertedDataDir} ${cfg.dataDir}
    '';
  };
}
