# The modules evaluated, without home-manager or nix-darwin themselves (their
# options stubbed: nothing to download), for Linux and macOS: the units they
# write, checked against today's setups (THEBATTLESHIP's server, mount and
# tray in one process, and in the deprecated split layout; a VPS's server and
# web client; a laptop on another machine's server; a Mac's daemon). Built as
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
        warnings = list;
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
      warnings = list;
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
battleshipDrive = {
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
  battleship = hm pkgs { services.drive = battleshipDrive; };
  # The same, staged: the layout before drive#215 (deprecated).
  battleshipSplit = hm pkgs { services.drive = battleshipDrive // { layout = "split"; }; };

  # A laptop on another machine's server.
  laptop = hm pkgs {
    services.drive = {
      enable = true;
      mount.enable = true;
    };
  };

  # A small laptop that keeps no catalog: it asks the server to search.
  smallLaptop = hm pkgs {
    services.drive = {
      enable = true;
      mount.enable = true;
      search.catalog = "peer";
    };
  };

  vps = hm pkgs {
    services.drive = {
      enable = true;
      relays = [ "https://relay.example.com" ];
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
    # One process (drive#215): the mount with the server in it.
    (expect "battleship: one unit, drive mount ~/Drive with the server's flags" (
      has (svc battleship).drive.Service.ExecStart "drive drive mount /home/cody/Drive --server --server-listen 127.0.0.1:8096 --server-data data --server-org codywright --server-issuer https://auth.fasttrackstudio.app --server-app '/=target/dx/drive-app/release/web/public' --server-app '/studio=${checkout}/studio/"
    ))
    (expect "battleship: no drive-server, no drive-mount" (
      !((svc battleship) ? drive-server) && !((svc battleship) ? drive-mount)
    ))
    (expect "battleship: the server's working directory" (
      (svc battleship).drive.Service.WorkingDirectory == "${checkout}/drive"
    ))
    (expect "battleship: the server's folders mounted first" (
      (svc battleship).drive.Unit.RequiresMountsFor == [ "${checkout}/drive" ]
    ))
    (expect "battleship: the mount's PATH and both environments" (
      let
        e = envOf (svc battleship).drive;
      in
      has e.PATH "/run/wrappers/bin" && e.OTEL_EXPORTER_OTLP_ENDPOINT == "http://127.0.0.1:4318"
    ))
    (expect "battleship: the tray" (
      has (svc battleship).drive-desktop.Service.ExecStart "drive-desktop drive-app --background"
    ))
    (expect "battleship: restart order drive (checked as server and agent), desktop" (
      (envOf (svc battleship).drive-update).DRIVE_UPDATE_UNITS
      == "server+mount=drive.service desktop=drive-desktop.service"
    ))
    (expect "battleship: health at the server's address" (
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
    (expect "battleship: no warning" (battleship.warnings == [ ]))
    # The split layout, for one release (deprecated).
    (expect "split: the node's flags" (
      has (svc battleshipSplit).drive-server.Service.ExecStart "drive-node drive-node --listen 127.0.0.1:8096 --data data --org codywright --issuer https://auth.fasttrackstudio.app --app '/=target/dx/drive-app/release/web/public' --app '/studio=${checkout}/studio/"
    ))
    (expect "split: the node's working directory" (
      (svc battleshipSplit).drive-server.Service.WorkingDirectory == "${checkout}/drive"
    ))
    (expect "split: drive mount ~/Drive, no server in it" (
      has (svc battleshipSplit).drive-mount.Service.ExecStart "drive drive mount /home/cody/Drive --no-server"
    ))
    (expect "split: the mount after the server, no one unit" (
      (svc battleshipSplit).drive-mount.Unit.After == [ "drive-server.service" ]
      && !((svc battleshipSplit) ? drive)
    ))
    (expect "split: restart order server, mount, desktop" (
      (envOf (svc battleshipSplit).drive-update).DRIVE_UPDATE_UNITS
      == "server=drive-server.service mount=drive-mount.service desktop=drive-desktop.service"
    ))
    (expect "split: deprecated" (
      lib.length battleshipSplit.warnings == 1
      && has (lib.head battleshipSplit.warnings) "deprecated"
    ))
    (expect "laptop: no server here" (
      has (svc laptop).drive.Service.ExecStart "drive drive mount /home/cody/Drive --no-server"
      && (envOf (svc laptop).drive-update).DRIVE_UPDATE_UNITS == "mount=drive.service"
    ))
    (expect "small laptop: searches asked of a peer" (
      has (svc smallLaptop).drive.Service.ExecStart "drive drive mount /home/cody/Drive --no-server --search-catalog peer"
    ))
    (expect "vps: the server and web in drive serve, no mount, no tray" (
      has (svc vps).drive.Service.ExecStart "drive drive serve --server --server-listen 127.0.0.1:8096 --server-data /home/cody/.local/share/drive-node --server-org codywright --server-app '/=/srv/drive-web'"
      && !((svc vps) ? drive-server)
      && !((svc vps) ? drive-mount)
      && !((svc vps) ? drive-desktop)
    ))
    (expect "vps: checked as a server" (
      (envOf (svc vps).drive-update).DRIVE_UPDATE_UNITS == "server=drive.service"
    ))
    (expect "battleship (one): ours, then n0's, to the server in the process" (
      has (svc battleship).drive.Service.ExecStart "--server-relay https://relay.fasttrackstudio.app,n0"
    ))
    (expect "battleship (one): and to its agent, beside its environment" (
      (envOf (svc battleship).drive).DRIVE_RELAY == "https://relay.fasttrackstudio.app,n0"
      && (envOf (svc battleship).drive).OTEL_EXPORTER_OTLP_ENDPOINT == "http://127.0.0.1:4318"
    ))
    (expect "battleship (split): to drive-node and to the mount" (
      has (svc battleshipSplit).drive-server.Service.ExecStart "--relay https://relay.fasttrackstudio.app,n0"
      && (envOf (svc battleshipSplit).drive-mount).DRIVE_RELAY == "https://relay.fasttrackstudio.app,n0"
    ))
    (expect "vps: a list replaces the default" (
      has (svc vps).drive.Service.ExecStart "--server-relay https://relay.example.com"
      && !(has (svc vps).drive.Service.ExecStart "n0")
      && (envOf (svc vps).drive).DRIVE_RELAY == "https://relay.example.com"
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
      lib.take 2 macHm.launchd.agents.drive.config.ProgramArguments == [ "/bin/sh" "-c" ]
      && lib.drop 8 macHm.launchd.agents.drive.config.ProgramArguments == [
        "serve"
        "--no-server"
      ]
      && !(macHm.launchd.agents ? drive-server)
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
      && lib.take 2 mac.launchd.daemons.drive-agent.serviceConfig.ProgramArguments == [ "/bin/sh" "-c" ]
      && lib.drop 8 mac.launchd.daemons.drive-agent.serviceConfig.ProgramArguments == [
        "serve"
        "--no-server"
      ]
    ))
    (expect "mac: checked as the agent" (
      mac.launchd.daemons.drive-update.serviceConfig.EnvironmentVariables.DRIVE_UPDATE_UNITS
      == "mount=app.fasttrackstudio.drive"
    ))
    (expect "mac: updates Drive.app too" (
      mac.launchd.daemons.drive-update.serviceConfig.EnvironmentVariables.DRIVE_UPDATE_APP == "1"
    ))
    (expect "mac: the tarball fallback" (
      mac.launchd.daemons.drive-update.serviceConfig.EnvironmentVariables.DRIVE_UPDATE_TARBALL == "auto"
    ))
    (expect "mac: the daemon's relays" (
      mac.launchd.daemons.drive-agent.serviceConfig.EnvironmentVariables.DRIVE_RELAY
      == "https://relay.fasttrackstudio.app,n0"
    ))
    (expect "mac (home-manager): the agent's relays" (
      macHm.launchd.agents.drive.config.EnvironmentVariables.DRIVE_RELAY
      == "https://relay.fasttrackstudio.app,n0"
    ))
    (expect "mac: Drive.app in the menu bar" (mac.launchd.user.agents ? drive-app))
  ];

  units = {
    battleship = svc battleship // {
      timers = battleship.systemd.user.timers;
    };
    battleshipSplit = svc battleshipSplit;
    laptop = svc laptop;
    vps = svc vps;
    macHm = macHm.launchd.agents;
    mac = mac.launchd.daemons;
  };
in
assert lib.all lib.id checks;
# The JSON names darwin store paths: their context would make this Linux
# derivation build them.
pkgs.writeText "drive-modules.json" (builtins.unsafeDiscardStringContext (builtins.toJSON units))
