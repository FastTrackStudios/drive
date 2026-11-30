# home-manager: services.drive. Linux: systemd user units (drive-server,
# drive-mount, drive-desktop, drive-update.timer). macOS: launchd agents
# (the server and `drive serve`; Drive.app needs the nix-darwin module).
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
          (lib.mkIf cfg.server.enable {
            drive-server = {
              Unit = {
                Description = "Drive server (drive-node)${lib.optionalString cfg.web.enable " and the web client"}";
                After = [ "network-online.target" ];
                RequiresMountsFor = lib.filter (lib.hasPrefix "/") (
                  [ cfg.server.dataDir ]
                  ++ lib.optional (cfg.server.workingDirectory != null) cfg.server.workingDirectory
                );
              };
              Service = {
                ExecStart = run "drive-node" "drive-node" (drive.serverArgs cfg);
                Environment = env cfg.server.environment;
                Restart = "on-failure";
                RestartSec = 5;
              }
              // lib.optionalAttrs (cfg.server.workingDirectory != null) {
                WorkingDirectory = cfg.server.workingDirectory;
              };
              Install.WantedBy = [ "default.target" ];
            };
          })

          # No unmount before it starts: one started beside a running
          # background process would take that one's mount away.
          (lib.mkIf cfg.mount.enable {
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
                # fusermount3: NixOS's setuid wrapper, else the distribution's.
                Environment = env (
                  {
                    PATH = "/run/wrappers/bin:${pkgs.fuse3}/bin:/run/current-system/sw/bin:/usr/bin:/bin";
                  }
                  // cfg.mount.environment
                );
                ExecStart = run "drive" "drive" (drive.mountArgs { inherit cfg isDarwin; });
                Restart = "on-failure";
                RestartSec = 5;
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
                      lib.optional cfg.server.enable "server=drive-server.service"
                      ++ lib.optional cfg.mount.enable "mount=drive-mount.service"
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
          (lib.mkIf cfg.server.enable {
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
          (lib.mkIf cfg.mount.enable {
            drive = {
              enable = true;
              config = {
                Label = label.mount;
                ProgramArguments = [
                  "${exec}"
                  "drive"
                  "drive"
                ]
                ++ drive.mountArgs { inherit cfg isDarwin; };
                RunAtLoad = true;
                KeepAlive = true;
                ThrottleInterval = 10;
                EnvironmentVariables = {
                  RUST_LOG = "drive_agent=info,drive=info,drive_native=warn";
                }
                // cfg.mount.environment;
                StandardOutPath = "${logs}/drive-agent.log";
                StandardErrorPath = "${logs}/drive-agent.log";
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
