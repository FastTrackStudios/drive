# What the home-manager and nix-darwin modules share: the options, the
# updater, the launcher the services start through, the node's command line.
{ lib }:
let
  inherit (lib) mkOption mkEnableOption types;
in
rec {
  # The options both modules have (services.drive.*). `defaults` gives the
  # platform's: { package, serverPackage, desktopPackage, stateDir, mountPath,
  # serverDataDir, isDarwin }.
  options =
    defaults:
    {
      enable = mkEnableOption "Drive, on this machine: its background process (the mount, the server) and, if wanted, the web apps and the desktop app";

      package = mkOption {
        type = types.package;
        default = defaults.package;
        defaultText = lib.literalExpression "drive.packages.\${system}.drive";
        description = ''
          Drive (`bin/drive`). The pinned fallback: the services run the
          version drive-update installed (`<stateDir>/current`) and this one
          only before its first update, or when updating is off.
        '';
      };
      serverPackage = mkOption {
        type = types.package;
        default = defaults.serverPackage;
        defaultText = lib.literalExpression "drive.packages.\${system}.drive-node";
        description = "The server (`bin/drive-node`); the pinned fallback, like `package`.";
      };

      version = mkOption {
        type = types.nullOr (types.strMatching "v[0-9]+\\.[0-9]+\\.[0-9]+");
        default = null;
        example = "v26.11.15";
        description = ''
          null: follow the latest published release. A tag: run that release
          (drive-update installs it, older or newer) and never move from it.
        '';
      };

      stateDir = mkOption {
        type = types.str;
        default = defaults.stateDir;
        description = "drive-update's state: `versions/<tag>` (GC roots) and `current`.";
      };

      layout = mkOption {
        type = types.enum [
          "one"
          "split"
        ];
        default = "one";
        description = ''
          one: one background process, `drive mount <path>` (or `drive
          serve`), with the server in it when `server.enable` (drive#215):
          a single unit (`drive`). split (deprecated, for one release, to
          stage a cutover): the layout before it, `drive-server`
          (drive-node) and `drive-mount` (`drive … --no-server`).
        '';
      };

      search.catalog = mkOption {
        type = types.enum [
          "full"
          "peer"
        ];
        default = "full";
        description = ''
          full: this machine keeps every location's index (downloaded
          from the other machines) and answers searches itself, offline
          too. peer, for small devices (a phone, a laptop short of disk):
          it downloads no other machine's index and asks a peer that
          keeps them, for now the server it is set up with (drive#215).
        '';
      };

      relays = mkOption {
        type = types.listOf types.str;
        default = [
          "https://relay.fasttrackstudio.app"
          "n0"
        ];
        example = [ "https://relay.example.com" ];
        description = ''
          The iroh relays for file transfers, in order: relay URLs, and `n0`
          for n0's public ones. Our own first, n0's as a fallback (the
          default). Given to the server (`--relay`) and the background
          process (`DRIVE_RELAY`, over the config's `relay`). A list
          replaces the default; [ ]: each program's own default (the same).
        '';
      };

      mount = {
        enable = mkEnableOption (
          if defaults.isDarwin then
            "the background process (`drive serve`; Finder's Drive is the File Provider)"
          else
            "the background process and its mount (`drive mount <path>`)"
        );
        path = mkOption {
          type = types.nullOr types.str;
          default = defaults.mountPath;
          description = ''
            Where Drive is mounted (Linux, FUSE). null: no mount, the
            background process runs `drive serve`. macOS always runs
            `drive serve`.
          '';
        };
        dir = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "The background process's folder (`--dir`); null: its default, ~/.local/share/drive-agent.";
        };
        environment = mkOption {
          type = types.attrsOf types.str;
          default = { };
          example = {
            OTEL_EXPORTER_OTLP_ENDPOINT = "http://127.0.0.1:4318";
          };
          description = "Environment for the background process.";
        };
      };

      server = {
        enable = mkEnableOption "the server: the space's sync and HTTP API (in Drive's own process; `layout = \"split\"`: drive-node)";
        listen = mkOption {
          type = types.str;
          default = "127.0.0.1:8096";
          description = "`--listen`.";
        };
        dataDir = mkOption {
          type = types.str;
          default = defaults.serverDataDir;
          description = "`--data`: the server's database and blobs. Relative to `workingDirectory` if relative.";
        };
        workingDirectory = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "The server's working directory (relative `dataDir` and web app folders resolve from it). null: none set.";
        };
        org = mkOption {
          type = types.nullOr types.str;
          default = null;
          example = "codywright";
          description = "`--org`.";
        };
        issuer = mkOption {
          type = types.nullOr types.str;
          default = null;
          example = "https://auth.fasttrackstudio.app";
          description = "`--issuer`: the sign-in issuer.";
        };
        extraArgs = mkOption {
          type = types.listOf types.str;
          default = [ ];
          description = "More server flags, as drive-node's (`--no-iroh`, `--relay URL`); in Drive's process each `--flag` is passed as `--server-flag`.";
        };
        environment = mkOption {
          type = types.attrsOf types.str;
          default = { };
          description = "Environment for the server.";
        };
      };

      web = {
        enable = mkEnableOption "the web client (drive-web): web apps the server serves";
        apps = mkOption {
          type = types.attrsOf types.str;
          default = { };
          example = {
            "/" = "/srv/drive-web/drive-app";
            "/studio" = "/srv/drive-web/studio";
          };
          description = "URL prefix → folder of a built web app (`--app PREFIX=DIR`; the longest prefix wins).";
        };
      };

      desktop.enable = mkEnableOption "the desktop app in the tray (`drive-app --background`)";

      autoUpdate = {
        enable = mkOption {
          type = types.bool;
          default = true;
          description = ''
            Follow Drive's releases: drive-update checks the latest
            published release every `interval`, fetches it from the binary
            cache (never compiling), smoke-tests it, switches, restarts the
            services, checks they are healthy and rolls back if not.
          '';
        };
        interval = mkOption {
          type = types.str;
          default = "15min";
          description = "How often to check (a systemd time span: 30s, 15min, 1h, 1d).";
        };
        restart = mkOption {
          type = types.enum [
            "immediate"
            "window"
            "manual"
          ];
          default = "immediate";
          description = ''
            immediate: switch as soon as a release is staged. window: stage
            at once, switch only inside `window`. manual: stage, and switch
            on `drive-update apply`.
          '';
        };
        window = mkOption {
          type = types.strMatching "[0-2][0-9]:[0-5][0-9]-[0-2][0-9]:[0-5][0-9]";
          default = "03:00-05:00";
          description = "Local time, HH:MM-HH:MM (may wrap midnight), for `restart = \"window\"`.";
        };
        keep = mkOption {
          type = types.ints.unsigned;
          default = 2;
          description = "Previous versions kept (GC roots) to roll back to.";
        };
        tokenFile = mkOption {
          type = types.nullOr types.str;
          default = null;
          description = "A file with a GitHub token, for GitHub's API rate limit. Optional.";
        };
        tarballFallback = mkOption {
          type = types.bool;
          default = defaults.isDarwin;
          defaultText = lib.literalExpression "pkgs.stdenv.isDarwin";
          description = ''
            When the binary cache has no package for this system, use the
            release's own tarball, checked against its SHA256SUMS (macOS: the
            release builds its binaries there; Linux: the cache always has them).
          '';
        };
      };
    }
    // lib.optionalAttrs (defaults ? desktopPackage) {
      desktopPackage = mkOption {
        type = types.nullOr types.package;
        default = defaults.desktopPackage;
        defaultText = lib.literalExpression "drive.packages.\${system}.drive-desktop";
        description = "The desktop app (`bin/drive-app`); the pinned fallback, like `package`.";
      };
    };

  # The updater runs when it follows releases or converges on a pin.
  updaterOn = cfg: cfg.autoUpdate.enable || cfg.version != null;

  # The node's command line, after the launcher.
  serverArgs =
    cfg:
    [
      "--listen"
      cfg.server.listen
      "--data"
      cfg.server.dataDir
    ]
    ++ lib.optionals (cfg.server.org != null) [
      "--org"
      cfg.server.org
    ]
    ++ lib.optionals (cfg.server.issuer != null) [
      "--issuer"
      cfg.server.issuer
    ]
    ++ lib.optionals cfg.web.enable (
      lib.concatMap (p: [
        "--app"
        "${p}=${cfg.web.apps.${p}}"
      ]) (lib.attrNames cfg.web.apps)
    )
    ++ lib.optionals (cfg.relays != [ ]) [
      "--relay"
      (relayList cfg)
    ]
    ++ cfg.server.extraArgs;

  # The relays as one value (`--relay`, `DRIVE_RELAY`).
  relayList = cfg: lib.concatStringsSep "," cfg.relays;

  # The relays for Drive's own process (its agent's endpoint): DRIVE_RELAY,
  # under `mount.environment`. Its server takes them as `--server-relay`.
  relayEnv = cfg: lib.optionalAttrs (cfg.relays != [ ]) { DRIVE_RELAY = relayList cfg; };


  # The server's flags as Drive's process takes them: `--flag` becomes
  # `--server-flag`, values unchanged.
  serverFlags =
    cfg:
    map (
      a: if lib.hasPrefix "--" a then "--server-${lib.removePrefix "--" a}" else a
    ) (serverArgs cfg);

  # Whether Drive runs as one process with the server in it (drive#215).
  one = cfg: cfg.layout == "one";

  # The one background process (layout one): runs when there is a mount or
  # a server to run.
  oneOn = cfg: one cfg && (cfg.mount.enable || cfg.server.enable);

  # Its command line, after the launcher: `drive mount <path>` (or `drive
  # serve`, also on a machine that is only a server) with the server's
  # settings, or `--no-server`.
  driveArgs =
    { cfg, isDarwin }:
    lib.optionals (cfg.mount.dir != null) [
      "--dir"
      cfg.mount.dir
    ]
    ++ (
      if cfg.mount.enable && !isDarwin && cfg.mount.path != null then
        [
          "mount"
          cfg.mount.path
        ]
      else
        [ "serve" ]
    )
    ++ (if cfg.server.enable then [ "--server" ] ++ serverFlags cfg else [ "--no-server" ])
    ++ searchArgs cfg;

  # Its units for drive-update, as "kinds=unit": checked as the server
  # (`/health`) and as the agent (`drive status`) when it is each.
  oneUnit =
    cfg: unit:
    "${
      lib.concatStringsSep "+" (
        lib.optional cfg.server.enable "server" ++ lib.optional cfg.mount.enable "mount"
      )
    }=${unit}";

  # The background process's command line, after the launcher (layout
  # split: the server runs on its own, so none in this process).
  mountArgs =
    { cfg, isDarwin }:
    lib.optionals (cfg.mount.dir != null) [
      "--dir"
      cfg.mount.dir
    ]
    ++ (
      if isDarwin || cfg.mount.path == null then
        [ "serve" ]
      else
        [
          "mount"
          cfg.mount.path
        ]
    )
    ++ [ "--no-server" ]
    ++ searchArgs cfg;

  # `--search-catalog peer` for a machine that keeps no catalog; nothing
  # for the default (full), so a release before drive#215's phase 4 still
  # takes the command line.
  searchArgs =
    cfg:
    lib.optionals (cfg.search.catalog != "full") [
      "--search-catalog"
      cfg.search.catalog
    ];

  # The packages drive-update fetches, and what each is pinned to.
  pinned =
    { cfg, isDarwin }:
    {
      drive = cfg.package;
    }
    // lib.optionalAttrs cfg.server.enable { drive-node = cfg.serverPackage; }
    //
      lib.optionalAttrs
        (!isDarwin && cfg.desktop.enable && cfg ? desktopPackage && cfg.desktopPackage != null)
        {
          drive-desktop = cfg.desktopPackage;
        };

  macStart = log: [
    "/bin/sh"
    "-c"
    (builtins.readFile ./mac-start.sh)
    "drive-start"
    log
  ];

  # drive-exec PACKAGE BIN ARGS...: the version drive-update installed, else
  # the pinned package. The services start through it, so a switch of
  # `current` takes effect at their next start.
  launcher =
    {
      pkgs,
      cfg,
      isDarwin,
    }:
    let
      pins = pinned { inherit cfg isDarwin; };
      on = if updaterOn cfg then "1" else "0";
    in
    pkgs.writeShellScript "drive-exec" ''
      pkg="$1" bin="$2"
      shift 2
      current=${lib.escapeShellArg "${cfg.stateDir}/current"}
      if [ ${on} = 1 ] && [ -x "$current/$pkg/bin/$bin" ]; then
        # The one process (drive#215) needs a release that runs the server
        # in it: one from before would run without a server.
        if [ ${if one cfg then "1" else "0"} = 1 ] && [ "$pkg" = drive ] && [ "$bin" = drive ] \
          && ! ${pkgs.gnugrep}/bin/grep -qa -- --server-listen "$current/$pkg/bin/$bin"; then
          echo "drive-exec: $current/$pkg runs no server in its process (from before drive#215); running the pinned package" >&2
        else
          exec "$current/$pkg/bin/$bin" "$@"
        fi
      fi
      case "$pkg" in
      ${lib.concatStrings (lib.mapAttrsToList (n: p: "${n}) exec ${p}/bin/\"$bin\" \"$@\" ;;\n") pins)}
      esac
      echo "drive-exec: no package $pkg" >&2
      exit 127
    '';

  # The CLI on PATH, through the launcher: `drive` is the version that runs.
  wrappers =
    {
      pkgs,
      cfg,
      isDarwin,
    }:
    let
      exec = launcher { inherit pkgs cfg isDarwin; };
      pins = pinned { inherit cfg isDarwin; };
      bins = {
        drive = [
          "drive"
          "drive-agent"
        ];
        drive-node = [ "drive-node" ];
        drive-desktop = [ "drive-app" ];
      };
    in
    pkgs.runCommand "drive-wrappers" { } (
      ''
        mkdir -p $out/bin
      ''
      + lib.concatStrings (
        lib.mapAttrsToList (
          pkg: _:
          lib.concatMapStrings (b: ''
            printf '#!/bin/sh\nexec %s %s %s "$@"\n' ${exec} ${pkg} ${b} >$out/bin/${b}
            chmod +x $out/bin/${b}
          '') bins.${pkg}
        ) pins
      )
    );

  updater =
    pkgs:
    pkgs.writeShellApplication {
      name = "drive-update";
      runtimeInputs = [
        pkgs.curl
        pkgs.jq
        pkgs.coreutils
        pkgs.gnused
        pkgs.gnugrep
        pkgs.gawk
        pkgs.findutils
        pkgs.gnutar
        pkgs.gzip
        pkgs.unzip
      ];
      # Shellchecked in checks.<system>.drive-update.
      checkPhase = "";
      text = builtins.readFile ./drive-update.sh;
    };

  # The updater's settings, for its service's environment. `units`: restart
  # order, "kind=unit" (server, mount, desktop).
  updaterEnv =
    {
      cfg,
      isDarwin,
      manager,
      units,
      app ? false,
    }:
    let
      pins = pinned { inherit cfg isDarwin; };
    in
    {
      DRIVE_UPDATE_STATE = cfg.stateDir;
      DRIVE_UPDATE_PACKAGES = lib.concatStringsSep " " (lib.attrNames pins);
      DRIVE_UPDATE_PINNED = lib.concatStringsSep " " (lib.mapAttrsToList (n: p: "${n}=${p}") pins);
      DRIVE_UPDATE_UNITS = lib.concatStringsSep " " units;
      DRIVE_UPDATE_MANAGER = manager;
      DRIVE_UPDATE_RESTART = cfg.autoUpdate.restart;
      DRIVE_UPDATE_WINDOW = cfg.autoUpdate.window;
      DRIVE_UPDATE_KEEP = toString cfg.autoUpdate.keep;
      DRIVE_UPDATE_TARBALL = if cfg.autoUpdate.tarballFallback then "auto" else "never";
      DRIVE_UPDATE_APP = if app then "1" else "0";
    }
    // lib.optionalAttrs (cfg.version != null) { DRIVE_UPDATE_VERSION = cfg.version; }
    // lib.optionalAttrs cfg.server.enable { DRIVE_UPDATE_SERVER_URL = "http://${cfg.server.listen}"; }
    // lib.optionalAttrs (cfg.mount.dir != null) { DRIVE_UPDATE_AGENT_DIR = cfg.mount.dir; }
    // lib.optionalAttrs (cfg.autoUpdate.tokenFile != null) {
      DRIVE_UPDATE_TOKEN_FILE = cfg.autoUpdate.tokenFile;
    };

  # The release target of a macOS system, for its tarball.
  target =
    system:
    {
      aarch64-darwin = "aarch64-apple-darwin";
      x86_64-darwin = "x86_64-apple-darwin";
      x86_64-linux = "x86_64-unknown-linux-gnu";
    }
    .${system} or "";

  # A systemd time span ("15min", "1h", "30s", "2d", "900") in seconds, for
  # launchd's StartInterval.
  seconds =
    span:
    let
      m = builtins.match "([0-9]+) *(s|sec|m|min|h|hr|d|)" span;
      n = lib.toInt (builtins.elemAt m 0);
      unit = builtins.elemAt m 1;
      mult =
        {
          "" = 1;
          s = 1;
          sec = 1;
          m = 60;
          min = 60;
          h = 3600;
          hr = 3600;
          d = 86400;
        }
        .${unit};
    in
    if m == null then
      throw "services.drive.autoUpdate.interval: not a simple time span: ${span}"
    else
      n * mult;

  warnings =
    cfg:
    lib.optional (cfg.enable && cfg.layout == "split") ''
      services.drive.layout = "split" is deprecated: the server runs in Drive's own process now (one `drive` unit, drive#215). Kept for one release to stage a cutover; remove the setting once this machine runs the one unit (docs/nix.md).
    '';

  assertions = cfg: [
    {
      assertion = cfg.web.enable -> cfg.server.enable;
      message = "services.drive.web needs services.drive.server: the server serves the web apps.";
    }
    {
      assertion = cfg.web.enable -> cfg.web.apps != { };
      message = "services.drive.web.apps is empty: give it a prefix and a folder (\"/\" = ...).";
    }
  ];
}
