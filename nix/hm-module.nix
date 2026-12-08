# home-manager: services.drive. Linux: systemd user units (drive, the one
# background process with the server in it; drive-desktop,
# drive-update.timer; `layout = "split"`, deprecated: drive-server and
# drive-mount instead of drive). macOS: launchd agents (`drive serve`, the
# server in it; Drive.app needs the nix-darwin module). docs/nix.md.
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
  isDarwin = pkgs.stdenv.hostPlatform.isDarwin;
  own = self.packages.${system} or { };
  home = config.home.homeDirectory;

  exec = drive.launcher { inherit pkgs cfg isDarwin; };
  run =
    pkg: bin: args:
    lib.escapeShellArgs (
      [
        "${exec}"
        pkg
        bin
      ]
      ++ args
    );
  # Quoted: systemd splits Environment= on spaces.
  env = attrs: lib.mapAttrsToList (n: v: "\"${n}=${v}\"") attrs;
  updater = drive.updater pkgs;
  updaterOn = drive.updaterOn cfg;
  hasDesktop = !isDarwin && cfg.desktop.enable && (cfg.desktopPackage or null) != null;
  one = drive.one cfg;
  oneOn = drive.oneOn cfg;
  split = !one;
  mountEnv = {
    # fusermount3: NixOS's setuid wrapper, else the distribution's.
    PATH = "/run/wrappers/bin:${pkgs.fuse3}/bin:/run/current-system/sw/bin:/usr/bin:/bin";
  };
  # The folders the server needs mounted before it starts.
  serverMounts = lib.filter (lib.hasPrefix "/") (
    [ cfg.server.dataDir ]
    ++ lib.optional (cfg.server.workingDirectory != null) cfg.server.workingDirectory
  );

  # What drive-update needs from the system: nix, systemctl or launchctl.
  systemPath = lib.concatStringsSep ":" [
    "${home}/.nix-profile/bin"
    "/etc/profiles/per-user/${config.home.username}/bin"
    "/run/current-system/sw/bin"
    "/nix/var/nix/profiles/default/bin"
    "/usr/bin"
    "/bin"
    "/usr/sbin"
    "/sbin"
  ];

  label = {
    server = "app.fasttrackstudio.drive.server";
    mount = "app.fasttrackstudio.drive";
    update = "app.fasttrackstudio.drive.update";
  };
  logs = "${home}/Library/Logs";
in
{
  options.services.drive = drive.options (
    {
      inherit isDarwin;
      package = own.drive or pkgs.emptyDirectory;
      serverPackage = own.drive-node or pkgs.emptyDirectory;
      stateDir = "${config.xdg.stateHome}/drive";
      mountPath = "${home}/Drive";
      serverDataDir = "${config.xdg.dataHome}/drive-node";
    }
    // lib.optionalAttrs (!isDarwin) { desktopPackage = own.drive-desktop or null; }
  );

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      {
        warnings = drive.warnings cfg;
        assertions = drive.assertions cfg ++ [
          {
            assertion = !(isDarwin && cfg.desktop.enable);
            message = "services.drive.desktop on macOS: Drive.app installs into /Applications, which needs the nix-darwin module (drive.darwinModules.default).";
          }
        ];
        home.packages = [
          (lib.hiPrio (drive.wrappers { inherit pkgs cfg isDarwin; }))
        ]
        ++ lib.optional updaterOn updater
        # The desktop entry and icons.
        ++ lib.optional hasDesktop cfg.desktopPackage;
      }

      (lib.mkIf (!isDarwin) {
        systemd.user.services = lib.mkMerge [
          # The one background process (drive#215): the mount (or `drive
          # serve`) and the server in it. No unmount before it starts: one
          # started beside a running background process would take that
          # one's mount away.
          (lib.mkIf oneOn {
            drive = {
              Unit = {
                Description =
                  (
                    if cfg.mount.enable && cfg.mount.path != null then
                      "Drive and its mount at ${cfg.mount.path}"
                    else
                      "Drive (drive serve)"
                  )
                  + lib.optionalString cfg.server.enable ", with its server${lib.optionalString cfg.web.enable " and the web client"}";
                After = [ "network-online.target" ];
                RequiresMountsFor = lib.optionals cfg.server.enable serverMounts;
              };
              Service = {
                Environment = env (
                  lib.optionalAttrs cfg.mount.enable mountEnv
                  // lib.optionalAttrs cfg.server.enable cfg.server.environment
                  // drive.relayEnv cfg
                  // cfg.mount.environment
                );
                ExecStart = run "drive" "drive" (drive.driveArgs { inherit cfg isDarwin; });
                Restart = "on-failure";
                RestartSec = 5;
                # A crash loop backs off (5 s up to 5 min) instead of
                # restarting every 5 s for good (a full disk: 47 SIGBUS
                # crashes in a row, each start taking memory and writing).
                RestartSteps = 6;
                RestartMaxDelaySec = 300;
              }
              // lib.optionalAttrs (cfg.server.enable && cfg.server.workingDirectory != null) {
                WorkingDirectory = cfg.server.workingDirectory;
              };
              Install.WantedBy = [ "default.target" ];
            };
          })

          # layout = "split" (deprecated): the server on its own.
          (lib.mkIf (split && cfg.server.enable) {
            drive-server = {
              Unit = {
                Description = "Drive server (drive-node)${lib.optionalString cfg.web.enable " and the web client"}";
                After = [ "network-online.target" ];
                RequiresMountsFor = serverMounts;
              };
              Service = {
                ExecStart = run "drive-node" "drive-node" (drive.serverArgs cfg);
                Environment = env cfg.server.environment;
                Restart = "on-failure";
                RestartSec = 5;
                # A crash loop backs off (5 s up to 5 min) instead of
                # restarting every 5 s for good (a full disk: 47 SIGBUS
                # crashes in a row, each start taking memory and writing).
                RestartSteps = 6;
                RestartMaxDelaySec = 300;
              }
              // lib.optionalAttrs (cfg.server.workingDirectory != null) {
                WorkingDirectory = cfg.server.workingDirectory;
              };
              Install.WantedBy = [ "default.target" ];
            };
          })

          (lib.mkIf (split && cfg.mount.enable) {
            drive-mount = {
              Unit = {
                Description =
                  if cfg.mount.path == null then
                    "Drive (drive serve)"
                  else
                    "Drive and its mount at ${cfg.mount.path}";
                After = lib.optional cfg.server.enable "drive-server.service";
              };
              Service = {
                Environment = env (mountEnv // drive.relayEnv cfg // cfg.mount.environment);
                ExecStart = run "drive" "drive" (drive.mountArgs { inherit cfg isDarwin; });
                Restart = "on-failure";
                RestartSec = 5;
                # A crash loop backs off (5 s up to 5 min) instead of
                # restarting every 5 s for good (a full disk: 47 SIGBUS
                # crashes in a row, each start taking memory and writing).
                RestartSteps = 6;
                RestartMaxDelaySec = 300;
              };
              Install.WantedBy = [ "default.target" ];
            };
          })

          (lib.mkIf hasDesktop {
            drive-desktop = {
              Unit = {
                Description = "Drive in the system tray";
                PartOf = [ "graphical-session.target" ];
                After = [ "graphical-session.target" ];
              };
              Service = {
                ExecStart = run "drive-desktop" "drive-app" [ "--background" ];
                Restart = "on-failure";
                RestartSec = 5;
                # A crash loop backs off (5 s up to 5 min) instead of
                # restarting every 5 s for good (a full disk: 47 SIGBUS
                # crashes in a row, each start taking memory and writing).
                RestartSteps = 6;
                RestartMaxDelaySec = 300;
              };
              Install.WantedBy = [ "graphical-session.target" ];
            };
          })

          (lib.mkIf updaterOn {
            drive-update = {
              Unit = {
                Description = "Drive: follow its releases (drive-update)";
                After = [ "network-online.target" ];
              };
              Service = {
                Type = "oneshot";
                ExecStart = "${updater}/bin/drive-update check";
                Environment = env (
                  drive.updaterEnv {
                    inherit cfg isDarwin;
                    manager = "systemd-user";
                    units =
                      (
                        if one then
                          lib.optional oneOn (drive.oneUnit cfg "drive.service")
                        else
                          lib.optional cfg.server.enable "server=drive-server.service"
                          ++ lib.optional cfg.mount.enable "mount=drive-mount.service"
                      )
                      ++ lib.optional hasDesktop "desktop=drive-desktop.service";
                  }
                  // {
                    PATH = systemPath;
                  }
                );
              };
            };
          })
        ];

        systemd.user.timers = lib.mkIf updaterOn {
          drive-update = {
            Unit.Description = "Drive: check for a release every ${cfg.autoUpdate.interval}";
            Timer = {
              OnStartupSec = "2min";
              OnUnitActiveSec = cfg.autoUpdate.interval;
              RandomizedDelaySec = "1min";
            };
            Install.WantedBy = [ "timers.target" ];
          };
        };
      })

      (lib.mkIf isDarwin {
        launchd.agents = lib.mkMerge [
          (lib.mkIf (split && cfg.server.enable) {
            drive-server = {
              enable = true;
              config = {
                Label = label.server;
                ProgramArguments = [
                  "${exec}"
                  "drive-node"
                  "drive-node"
                ]
                ++ drive.serverArgs cfg;
                RunAtLoad = true;
                KeepAlive = true;
                ThrottleInterval = 10;
                EnvironmentVariables = cfg.server.environment;
                StandardOutPath = "${logs}/drive-server.log";
                StandardErrorPath = "${logs}/drive-server.log";
              }
              // lib.optionalAttrs (cfg.server.workingDirectory != null) {
                WorkingDirectory = cfg.server.workingDirectory;
              };
            };
          })
          # The one background process: `drive serve`, the server in it
          # when `server.enable` (layout split: without it).
          (lib.mkIf (if one then oneOn else cfg.mount.enable) {
            drive = {
              enable = true;
              config = {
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
                RunAtLoad = true;
                KeepAlive = true;
                ThrottleInterval = 10;
                EnvironmentVariables = {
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
            };
          })
          (lib.mkIf updaterOn {
            drive-update = {
              enable = true;
              config = {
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
                    manager = "launchd-gui";
                    units =
                      if one then
                        lib.optional oneOn (drive.oneUnit cfg label.mount)
                      else
                        lib.optional cfg.server.enable "server=${label.server}"
                        ++ lib.optional cfg.mount.enable "mount=${label.mount}";
                  }
                  // {
                    PATH = systemPath;
                    DRIVE_UPDATE_TARGET = drive.target system;
                  };
                StandardOutPath = "${logs}/drive-update.log";
                StandardErrorPath = "${logs}/drive-update.log";
              };
            };
          })
        ];
      })
    ]
  );
}
