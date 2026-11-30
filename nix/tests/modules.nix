# The modules evaluated, without home-manager or nix-darwin themselves (their
# options stubbed: nothing to download), for Linux and macOS: the units they
# write, checked against today's setups (THEBATTLESHIP's node, mount and tray,
# a VPS's server and web client, a Mac's daemon). Built as
# checks.<system>.modules; its output is the units as JSON.
{
  self,
  lib,
  pkgs,
  darwinPkgs,
}:
let
  inherit (lib) mkOption types;
  anything = mkOption {
    type = types.attrsOf types.anything;
    default = { };
  };
  list = mkOption {
    type = types.listOf types.anything;
    default = [ ];
  };

  hmStubs =
    { config, ... }:
    {
      options = {
        assertions = list;
        home.packages = list;
        home.homeDirectory = mkOption { type = types.str; };
        home.username = mkOption { type = types.str; };
        xdg.stateHome = mkOption {
          type = types.str;
          default = "${config.home.homeDirectory}/.local/state";
        };
        xdg.dataHome = mkOption {
          type = types.str;
          default = "${config.home.homeDirectory}/.local/share";
        };
        systemd.user.services = anything;
        systemd.user.timers = anything;
        launchd.agents = anything;
      };
    };

  darwinStubs = {
    options = {
      assertions = list;
      environment.systemPackages = list;
      launchd.daemons = anything;
      launchd.user.agents = anything;
      system.activationScripts.postActivation.text = mkOption {
        type = types.lines;
        default = "";
      };
    };
  };

  eval =
    {
      module,
      stubs,
      p,
      config,
    }:
    let
      r = lib.evalModules {
        modules = [
          stubs
          module
          config
          { _module.args.pkgs = p; }
        ];
      };
      failed = lib.filter (a: !a.assertion) r.config.assertions;
    in
    if failed != [ ] then throw (lib.concatMapStringsSep "\n" (a: a.message) failed) else r.config;

  hm =
    p: config:
    eval {
      module = self.homeManagerModules.default;
      stubs = hmStubs;
      inherit p;
      config = {
        home.homeDirectory = "/home/cody";
        home.username = "cody";
      }
      // config;
    };

  checkout = "/run/media/Development/fasttrackstudio";

  # THEBATTLESHIP today (nix-config hosts/THEBATTLESHIP/drive.nix).
  battleship = hm pkgs {
    services.drive = {
      enable = true;
      mount.enable = true;
      mount.environment.OTEL_EXPORTER_OTLP_ENDPOINT = "http://127.0.0.1:4318";
      desktop.enable = true;
      server = {
        enable = true;
        listen = "127.0.0.1:8096";
        workingDirectory = "${checkout}/drive";
        dataDir = "data";
        org = "codywright";
        issuer = "https://auth.fasttrackstudio.app";
        environment.OTEL_EXPORTER_OTLP_ENDPOINT = "http://127.0.0.1:4318";
      };
      web = {
        enable = true;
        apps = {
          "/" = "target/dx/drive-app/release/web/public";
          "/studio" = "${checkout}/studio/target/dx/studio-app/debug/web/public";
        };
      };
    };
  };

  vps = hm pkgs {
    services.drive = {
      enable = true;
      server.enable = true;
      server.org = "codywright";
      web.enable = true;
      web.apps."/" = "/srv/drive-web";
      autoUpdate.restart = "window";
      autoUpdate.window = "04:00-05:00";
    };
  };

  pinned = hm pkgs {
    services.drive = {
      enable = true;
      mount.enable = true;
      version = "v26.11.15";
      autoUpdate.enable = false;
    };
  };

  off = hm pkgs {
    services.drive = {
      enable = true;
      mount.enable = true;
      autoUpdate.enable = false;
    };
  };

  macHm = hm darwinPkgs {
    home.homeDirectory = "/Users/rat";
    home.username = "rat";
    services.drive = {
      enable = true;
      mount.enable = true;
      autoUpdate.interval = "1h";
    };
  };

  mac = eval {
    module = self.darwinModules.default;
    stubs = darwinStubs;
    p = darwinPkgs;
    config = {
      services.drive = {
        enable = true;
        user = "rat";
        mount.enable = true;
        desktop.enable = true;
        appPackage = darwinPkgs.emptyDirectory;
      };
    };
  };

  svc = c: c.systemd.user.services;
  envOf =
    unit:
    lib.listToAttrs (
      map (
        e:
        let
          kv = lib.splitString "=" (
            lib.removeSuffix "\"" (lib.removePrefix "\"" (builtins.unsafeDiscardStringContext e))
          );
        in
        lib.nameValuePair (lib.head kv) (lib.concatStringsSep "=" (lib.tail kv))
      ) unit.Service.Environment
    );
  has = s: sub: lib.hasInfix sub s;
  expect = what: cond: if cond then true else throw "checks.modules: ${what}";

  checks = [
    (expect "battleship: the node's flags" (
      has (svc battleship).drive-server.Service.ExecStart "drive-node drive-node --listen 127.0.0.1:8096 --data data --org codywright --issuer https://auth.fasttrackstudio.app --app '/=target/dx/drive-app/release/web/public' --app '/studio=${checkout}/studio/"
    ))
    (expect "battleship: the node's working directory" (
      (svc battleship).drive-server.Service.WorkingDirectory == "${checkout}/drive"
    ))
    (expect "battleship: drive mount ~/Drive" (
      has (svc battleship).drive-mount.Service.ExecStart "drive drive mount /home/cody/Drive"
    ))
    (expect "battleship: the mount after the server" (
      (svc battleship).drive-mount.Unit.After == [ "drive-server.service" ]
    ))
    (expect "battleship: the tray" (
      has (svc battleship).drive-desktop.Service.ExecStart "drive-desktop drive-app --background"
    ))
    (expect "battleship: restart order server, mount, desktop" (
      (envOf (svc battleship).drive-update).DRIVE_UPDATE_UNITS
      == "server=drive-server.service mount=drive-mount.service desktop=drive-desktop.service"
    ))
    (expect "battleship: health at the node's address" (
      (envOf (svc battleship).drive-update).DRIVE_UPDATE_SERVER_URL == "http://127.0.0.1:8096"
    ))
    (expect "battleship: fetches all three" (
      (envOf (svc battleship).drive-update).DRIVE_UPDATE_PACKAGES == "drive drive-desktop drive-node"
    ))
    (expect "battleship: every 15 minutes" (
      battleship.systemd.user.timers.drive-update.Timer.OnUnitActiveSec == "15min"
    ))
    (expect "battleship: state under ~/.local/state/drive" (
      (envOf (svc battleship).drive-update).DRIVE_UPDATE_STATE == "/home/cody/.local/state/drive"
    ))
    (expect "vps: server and web, no mount, no tray" (
      (svc vps) ? drive-server && !((svc vps) ? drive-mount) && !((svc vps) ? drive-desktop)
    ))
    (expect "vps: the window" (
      (envOf (svc vps).drive-update).DRIVE_UPDATE_RESTART == "window"
      && (envOf (svc vps).drive-update).DRIVE_UPDATE_WINDOW == "04:00-05:00"
    ))
    (expect "pinned: the updater converges on the tag" (
      (envOf (svc pinned).drive-update).DRIVE_UPDATE_VERSION == "v26.11.15"
    ))
    (expect "off: no updater" (!((svc off) ? drive-update) && off.systemd.user.timers == { }))
    (expect "mac (home-manager): drive serve" (
      lib.drop 3 macHm.launchd.agents.drive.config.ProgramArguments == [ "serve" ]
    ))
    (expect "mac (home-manager): hourly" (
      macHm.launchd.agents.drive-update.config.StartInterval == 3600
    ))
    (expect "mac (home-manager): its tarball target" (
      macHm.launchd.agents.drive-update.config.EnvironmentVariables.DRIVE_UPDATE_TARGET
      == "aarch64-apple-darwin"
    ))
    (expect "mac: the daemon as rat, with today's label" (
      mac.launchd.daemons.drive-agent.serviceConfig.UserName == "rat"
      && mac.launchd.daemons.drive-agent.serviceConfig.Label == "app.fasttrackstudio.drive"
    ))
    (expect "mac: updates Drive.app too" (
      mac.launchd.daemons.drive-update.serviceConfig.EnvironmentVariables.DRIVE_UPDATE_APP == "1"
    ))
    (expect "mac: the tarball fallback" (
      mac.launchd.daemons.drive-update.serviceConfig.EnvironmentVariables.DRIVE_UPDATE_TARBALL == "auto"
    ))
    (expect "mac: Drive.app in the menu bar" (mac.launchd.user.agents ? drive-app))
  ];

  units = {
    battleship = svc battleship // {
      timers = battleship.systemd.user.timers;
    };
    vps = svc vps;
    macHm = macHm.launchd.agents;
    mac = mac.launchd.daemons;
  };
in
assert lib.all lib.id checks;
# The JSON names darwin store paths: their context would make this Linux
# derivation build them.
pkgs.writeText "drive-modules.json" (builtins.unsafeDiscardStringContext (builtins.toJSON units))
