{ relayPackages, relayNixpkgs }:
{ config, lib, pkgs, ... }:
let
  cfg = config.services.straps-relay;
  system = pkgs.stdenv.hostPlatform.system;
  pinnedPkgs = relayNixpkgs.legacyPackages.${system};
  relay = lib.getExe relayPackages.${system}.default;
  socket = "/run/straps-relay-kvrocks/kvrocks.sock";
  kvrocksConfig = pinnedPkgs.writeText "straps-relay-kvrocks.conf" ''
    unixsocket ${socket}
    unixsocketperm 700
    daemonize no
    supervised systemd
    cluster-enabled no
    dir /var/lib/straps-relay-kvrocks
    rocksdb.block_cache_size 128
    rocksdb.write_options.disable_wal no
    lua-strict-key-accessing no
    slowlog-log-slower-than -1
  '';
  sandbox = {
    User = "straps-relay";
    Group = "straps-relay";
    UMask = "0077";
    NoNewPrivileges = true;
    ProtectSystem = "strict";
    ProtectHome = true;
    PrivateTmp = true;
  };
  relayUnit = command: {
    requires = [ "straps-relay-kvrocks.service" ];
    after = [ "straps-relay-kvrocks.service" ];
    environment.STRAPS_RELAY_KVROCKS_URL = "redis+unix://${socket}";
    serviceConfig = sandbox // {
      LoadCredential = "relay.json:${cfg.configFile}";
      ExecStart = "${relay} ${command} %d/relay.json";
    };
  };
  serve = relayUnit "serve";
in
{
  options.services.straps-relay = {
    enable = lib.mkEnableOption "the Straps messaging relay and its dedicated Kvrocks instance";
    adminOrigin = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "https://relay.example.org";
      description = "Enable phone approval at this fixed HTTPS origin behind the operator's proxy.";
    };
    pairing.enable = lib.mkOption {
      type = lib.types.bool;
      default = cfg.adminOrigin != null;
      defaultText = lib.literalExpression "config.services.straps-relay.adminOrigin != null";
      description = "Serve the short-lived pairing slots under /v1/pairing/ that `straps-message-client pair` and the Straps Messages app use to exchange a new pair. The slots need no authentication: any client that reaches the relay can create up to 16 of them. Defaults to true whenever adminOrigin is set.";
    };
    configFile = lib.mkOption {
      type = lib.types.str;
      default = "/etc/straps-relay/relay.json";
      description = "Absolute runtime path to the root-owned relay JSON, outside the Nix store.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [ {
      assertion = builtins.match "(/[a-zA-Z0-9._-]+)+" cfg.configFile != null
        && !(lib.hasPrefix "${builtins.storeDir}/" cfg.configFile)
        && !(lib.any (part: part == "." || part == "..") (lib.splitString "/" cfg.configFile));
      message = "services.straps-relay.configFile must be an absolute path outside the Nix store with only letters, digits, dots, underscores, hyphens, and slashes, and no dot or dot-dot components.";
    } {
      assertion = !cfg.pairing.enable || cfg.adminOrigin != null;
      message = "services.straps-relay.pairing.enable requires services.straps-relay.adminOrigin, because code-paired routes are approved on the admin page.";
    } ];

    environment.systemPackages = lib.optional (cfg.adminOrigin != null) relayPackages.${system}.default;
    users.groups.straps-relay = { };
    users.users.straps-relay = {
      isSystemUser = true;
      group = "straps-relay";
    };

    systemd.services.straps-relay-kvrocks = {
      description = "Dedicated Kvrocks database for Straps Relay";
      serviceConfig = sandbox // {
        Type = "notify";
        ExecStart = "${lib.getExe pinnedPkgs.kvrocks} -c ${kvrocksConfig}";
        RuntimeDirectory = "straps-relay-kvrocks";
        RuntimeDirectoryMode = "0700";
        StateDirectory = "straps-relay-kvrocks";
        StateDirectoryMode = "0700";
        RestrictAddressFamilies = [ "AF_UNIX" ];
        Restart = "on-failure";
      };
    };

    systemd.services.straps-relay-init = lib.recursiveUpdate (relayUnit "init") {
      description = "Initialize an empty Straps Relay database";
      serviceConfig.Type = "oneshot";
    };

    systemd.services.straps-relay = lib.recursiveUpdate serve {
      description = "Straps messaging relay";
      environment = lib.optionalAttrs (cfg.adminOrigin != null) {
        STRAPS_RELAY_ADMIN_ORIGIN = cfg.adminOrigin;
      } // lib.optionalAttrs cfg.pairing.enable {
        STRAPS_RELAY_PAIRING = "1";
      };
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        Restart = "on-failure";
        RestartSec = "5s";
      } // lib.optionalAttrs (cfg.adminOrigin != null) {
        RuntimeDirectory = "straps-relay-admin";
        RuntimeDirectoryMode = "0700";
      };
    };
  };
}
