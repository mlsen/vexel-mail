# NixOS module: `programs.vexel-mail`.
#
#   inputs.vexel-mail.url = "github:mlsen/vexel-mail";
#   modules = [ inputs.vexel-mail.nixosModules.default { programs.vexel-mail.enable = true; } ];
#
# Installs the package (with its .desktop file, icon and mailto: handler) and runs
# `vexel-mail daemon` in every graphical session, on VEXEL DE as on any other desktop.
{ mkPackage }:
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.programs.vexel-mail;
in
{
  options.programs.vexel-mail = {
    enable = lib.mkEnableOption "VEXEL Mail, a native Wayland mail, calendar and contacts client";

    package = lib.mkOption {
      type = lib.types.package;
      default = mkPackage { inherit pkgs; };
      defaultText = lib.literalExpression "vexel-mail.lib.mkPackage { inherit pkgs; }";
      description = "The vexel-mail package to install.";
    };

    daemon.enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Run `vexel-mail daemon` as a systemd user service in graphical sessions: new-mail
        notifications (IMAP IDLE), calendar reminders and scheduled sends also work while
        the window is closed. It idles until an account is set up.
      '';
    };

    defaultMailClient = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Make VEXEL Mail the default handler for `mailto:` links (users can pick another one).";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];

    xdg.mime.defaultApplications = lib.mkIf cfg.defaultMailClient {
      "x-scheme-handler/mailto" = lib.mkDefault "vexel-mail.desktop";
    };

    systemd.user.services.vexel-mail-daemon = lib.mkIf cfg.daemon.enable {
      description = "VEXEL Mail background sync, reminders and notifications";
      # The session's environment (WAYLAND_DISPLAY, D-Bus) is there once the compositor has
      # started graphical-session.target; a click on a notification opens the window.
      partOf = [ "graphical-session.target" ];
      after = [ "graphical-session.target" ];
      wantedBy = [ "graphical-session.target" ];
      unitConfig.ConditionUser = "!@system";
      # The user's own tools: `password_cmd` (pass, oama, …), gpg, the browser for xdg-open.
      # A user unit only gets a minimal PATH otherwise.
      path = [
        "/run/wrappers"
        "/etc/profiles/per-user/%u"
        "/run/current-system/sw"
      ];
      serviceConfig = {
        ExecStart = "${lib.getExe cfg.package} daemon";
        # SIGTERM lets it finish sends that are under way (up to 30 s).
        TimeoutStopSec = 45;
        Restart = "on-failure";
        RestartSec = 10;
      };
    };
  };
}
