# nix-darwin: services.drive, as the Macs run Drive today. The background
# process (`drive serve`, with the server in it if wanted, drive#215; layout
# split, deprecated: the server a LaunchDaemon of its own) is a LaunchDaemon
# run as `user` (from boot, whoever is logged in); Drive.app is copied into
# /Applications (the system takes an app's File Provider extension from a
# real install) and opened in the menu bar at login; drive-update is a root
# LaunchDaemon, so it can restart the daemons and replace Drive.app.
# docs/nix.md.
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  drive = import ./lib.nix { inherit lib; };
  cfg = config.services.drive;
  system = pkgs.stdenv.hostPlatform.system;
  own = self.packages.${system} or { };
  isDarwin = true;
  home = cfg.home;

  exec = drive.launcher { inherit pkgs cfg isDarwin; };
  updater = drive.updater pkgs;
  updaterOn = drive.updaterOn cfg;
  one = drive.one cfg;
  oneOn = drive.oneOn cfg;

  label = {
    server = "app.fasttrackstudio.drive.server";
    # The label the Macs' daemon has had since 2026-11-24.
    mount = "app.fasttrackstudio.drive";
    update = "app.fasttrackstudio.drive.update";
    app = "app.fasttrackstudio.drive.app";
  };
  logs = "${home}/Library/Logs";
  mark = "/Library/Application Support/Drive/installed-from";
in
{
  options.services.drive =
    drive.options {
      inherit isDarwin;
      package = own.drive or pkgs.emptyDirectory;
      serverPackage = own.drive-node or pkgs.emptyDirectory;
      stateDir = "/Library/Application Support/Drive/updates";
      mountPath = null;
      serverDataDir = "${cfg.home}/.local/share/drive-node";
    }
    // {
      user = lib.mkOption {
        type = lib.types.str;
        example = "rat";
        description = "The macOS account whose Drive this is (its ~/.local/share/drive-agent); the daemons run as it.";
      };
      home = lib.mkOption {
        type = lib.types.str;
        default = "/Users/${cfg.user}";
        defaultText = lib.literalExpression ''"/Users/''${user}"'';
        description = "That account's home.";
      };
      appPackage = lib.mkOption {
        type = lib.types.nullOr lib.types.package;
        default = null;
        description = ''
          A package with Applications/Drive.app, installed into /Applications
          when `desktop.enable` (the fleet config's drive-app-release, from
          the release's zip). Once drive-update has installed a release,
          it keeps Drive.app current itself and a switch leaves it alone.
        '';
      };
    };

  config = lib.mkIf cfg.enable {
    warnings = drive.warnings cfg;
    assertions = drive.assertions cfg ++ [
      {
        assertion = cfg.desktop.enable -> cfg.appPackage != null;
        message = "services.drive.desktop on macOS needs services.drive.appPackage (a package with Applications/Drive.app).";
      }
    ];

    environment.systemPackages = [
      (lib.hiPrio (drive.wrappers { inherit pkgs cfg isDarwin; }))
    ]
    ++ lib.optional updaterOn updater;

    launchd.daemons = lib.mkMerge [
      (lib.mkIf (!one && cfg.server.enable) {
        drive-server.serviceConfig = {
          Label = label.server;
          ProgramArguments = [
            "${exec}"
            "drive-node"
            "drive-node"
          ]
          ++ drive.serverArgs cfg;
          UserName = cfg.user;
          RunAtLoad = true;
          KeepAlive = true;
          ThrottleInterval = 10;
          EnvironmentVariables = {
            HOME = home;
          }
          // cfg.server.environment;
          StandardOutPath = "${logs}/drive-server.log";
          StandardErrorPath = "${logs}/drive-server.log";
        }
        // lib.optionalAttrs (cfg.server.workingDirectory != null) {
          WorkingDirectory = cfg.server.workingDirectory;
        };
      })

      # The background process from boot, whoever is logged in. Finder's
      # Drive (the File Provider extension) reaches it in its own folder.
      (lib.mkIf (if one then oneOn else cfg.mount.enable) {
        drive-agent.serviceConfig = {
          Label = label.mount;
          ProgramArguments = [
            "${exec}"
            "drive"
            "drive"
          ]
          ++ (
            if one then
              drive.driveArgs { inherit cfg isDarwin; }
            else
              drive.mountArgs { inherit cfg isDarwin; }
          );
          UserName = cfg.user;
          RunAtLoad = true;
          KeepAlive = true;
          ThrottleInterval = 10;
          EnvironmentVariables = {
            HOME = home;
            RUST_LOG = "drive_agent=info,drive=info,drive_native=warn,drive_node=info,tower_http=warn";
          }
          // lib.optionalAttrs (one && cfg.server.enable) cfg.server.environment
          // drive.relayEnv cfg
          // cfg.mount.environment;
          StandardOutPath = "${logs}/drive-agent.log";
          StandardErrorPath = "${logs}/drive-agent.log";
        }
        // lib.optionalAttrs (one && cfg.server.enable && cfg.server.workingDirectory != null) {
          WorkingDirectory = cfg.server.workingDirectory;
        };
      })

      (lib.mkIf updaterOn {
        drive-update.serviceConfig = {
          Label = label.update;
          ProgramArguments = [
            "${updater}/bin/drive-update"
            "check"
          ];
          StartInterval = drive.seconds cfg.autoUpdate.interval;
          RunAtLoad = true;
          EnvironmentVariables =
            drive.updaterEnv {
              inherit cfg isDarwin;
              manager = "launchd-system";
              units =
                if one then
                  lib.optional oneOn (drive.oneUnit cfg label.mount)
                else
                  lib.optional cfg.server.enable "server=${label.server}"
                  ++ lib.optional cfg.mount.enable "mount=${label.mount}";
              app = cfg.desktop.enable;
            }
            // {
              HOME = "/var/root";
              PATH = "/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/bin:/bin:/usr/sbin:/sbin";
              DRIVE_UPDATE_TARGET = drive.target system;
            }
            # Its health check runs `drive status` against the user's folder.
            // lib.optionalAttrs (cfg.mount.enable && cfg.mount.dir == null) {
              DRIVE_UPDATE_AGENT_DIR = "${home}/.local/share/drive-agent";
            };
          StandardOutPath = "/var/log/drive-update.log";
          StandardErrorPath = "/var/log/drive-update.log";
        };
      })
    ];

    # In the menu bar at login (the app's own "Open at Login" would make a
    # second entry: leave it off).
    launchd.user.agents = lib.mkIf cfg.desktop.enable {
      drive-app.serviceConfig = {
        Label = label.app;
        ProgramArguments = [
          "/usr/bin/open"
          "-g"
          "-a"
          "/Applications/Drive.app"
          "--args"
          "--background"
        ];
        RunAtLoad = true;
      };
    };

    # Drive.app copied into /Applications, again only when the package
    # changes, and not once drive-update keeps it current.
    system.activationScripts.postActivation.text = lib.mkIf cfg.desktop.enable (
      lib.mkAfter ''
        app=${cfg.appPackage}/Applications/Drive.app
        if [ ${
          if updaterOn then "1" else "0"
        } = 1 ] && [ -L ${lib.escapeShellArg "${cfg.stateDir}/current"} ]; then
          : # drive-update installed Drive.app from a release
        elif [ "$(cat ${lib.escapeShellArg mark} 2>/dev/null)" != "$app" ]; then
          echo "drive: installing Drive.app from $app"
          rm -rf /Applications/Drive.app
          ditto "$app" /Applications/Drive.app
          chmod -R u+w /Applications/Drive.app
          mkdir -p "$(dirname ${lib.escapeShellArg mark})"
          echo "$app" >${lib.escapeShellArg mark}
        fi
      ''
    );
  };
}
