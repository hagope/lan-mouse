# Lan Mouse for Omarchy

Use branch `omarchy/keyboard-clipboard` of [hagope/lan-mouse](https://github.com/hagope/lan-mouse/tree/omarchy/keyboard-clipboard) on both ends. The **controller** has the physical keyboard. A **remote** receives its input. Run the steps below as the desktop user on each machine.

## Update an existing installation

On the controller and each remote, update the `omarchy/keyboard-clipboard` branch
with `git pull --ff-only` and run the build in step 2 below. Check the executable
path in `systemctl --user cat lan-mouse.service` and any drop-ins. Replace the
existing user binary at that path, which may be `~/.local/bin/lan-mouse` or
`~/.local/bin/lan-mouse-omarchy`. Preserve the config, certificate and startup
settings. Restart the user service and confirm the running daemon uses
`layer-shell` capture. No new pairing is necessary.

Cross to the remote and back. Only the destination should show a bright cyan
4-pixel border. On Hyprland, pause within 32 logical pixels of any edge and
check that the border stays lit. Move toward the center and check that it
clears once the 480 ms entry flash has ended. Approach an edge again to
relight it. The daemon draws it with the GUI closed.

To adjust the distance, put `edge_highlight_px = 32` above any tables in
`config.toml` on that machine. Zero keeps only the timed entry flash.
Existing installations use 32 automatically.

## Pointer recovery

Install this build on both sides. If both machines have an outgoing client
on the same shared edge, returning the pointer takes priority there. Test a
few round trips, then try starting a session from the other keyboard. On a
receive-only remote, no outgoing client for the controller is necessary.

To release the local pointer manually, hold **left Ctrl + left Shift + left
Super + left Alt** together on the sending machine (unless you customized
`release_bind`). The sender also releases if entry goes unacknowledged for
1 second or the active peer stops answering heartbeats for 2.5 seconds.
Leaving the mouse idle on a responsive remote keeps the connection active.

## Prompt for a remote machine agent

Replace the placeholder with the controller's full public fingerprint. You can use the same prompt on each remote.

> Set up this checkout of Lan Mouse on this Omarchy/Hyprland machine as a remote. Follow OMARCHY.md, build and install the custom version for my user, preserve my existing configuration and certificate, and switch the current Lan Mouse launch method to the new binary. The controller's verified SHA-256 fingerprint is CONTROLLER_FINGERPRINT. Allow that controller to send input and share plain text with this machine. Verify the running daemon and selected backends. Return this machine's hostname and public fingerprint, the commit, backup location, rollback instructions and any checks still needed. Keep private keys and clipboard contents out of your response.

## Build and install

1. Check the branch, commit, working tree and current launch method. Inspect the user's running processes and any Lan Mouse user service or autostart entry. Record any custom config path, certificate path, port or backend overrides. Keep the current installation running during the build.

   ```sh
   git status --short --branch
   git rev-parse HEAD
   pgrep -a -x lan-mouse
   systemctl --user cat lan-mouse.service
   command -v cargo rustc wl-copy wl-paste
   ```

   A missing service or process is fine. On Omarchy, common dependencies are `base-devel`, a current stable Rust toolchain, `gtk4`, `libadwaita`, `libx11`, `libxtst` and `wl-clipboard`. Install missing dependencies using the machine's usual package manager. Both clipboard utilities must be available to the daemon.

2. From the repository root, build with the lockfile and verify the version. The expected version is `0.12.0-omarchy.5`.

   ```sh
   cargo build --locked --release -p lan-mouse
   target/release/lan-mouse --version
   ```

3. Back up the current config and any user launcher, service override or previous custom binary you will change. Record their paths and which service was running. Keep the system package installed. Install the binary under a distinct name.

   ```sh
   install -Dm755 target/release/lan-mouse "$HOME/.local/bin/lan-mouse-omarchy"
   ```

## Pair and start

1. Read this machine's public fingerprint from **General** in Lan Mouse or use the command below. Adjust the path for `cert_path` or `--cert-path`. On a fresh installation the first daemon start generates a certificate, so run this check afterward. Keep each machine's existing key and certificate local.

   ```sh
   openssl x509 -in "${XDG_CONFIG_HOME:-$HOME/.config}/lan-mouse/lan-mouse.pem" -noout -fingerprint -sha256
   ```

2. Stop the existing Lan Mouse user service or quit its GUI and daemon cleanly. Check for remaining instances belonging to this user. The GUI reuses any running daemon. Avoid interrupting the user's only means of controlling the machine during the switch.

3. Edit the existing config, normally `~/.config/lan-mouse/config.toml`. Keep clients, hooks, ports, certificate settings and existing authorizations. Merge these **top-level** settings before any table headers. Replace the placeholder with the other machine's full colon-separated fingerprint. Keep any existing trusted clipboard peers.

   ```toml
   capture_backend = "layer-shell"
   clipboard_peers = ["OTHER_MACHINE_FINGERPRINT"]
   ```

   - **Remote** — Add the verified controller fingerprint to `clipboard_peers`. Check for that same fingerprint under `[authorized_fingerprints]`. If the user authorized input in the prompt and the entry is missing, add `"CONTROLLER_FINGERPRINT" = "controller"` to that table, creating it if needed. A remote needs no outgoing client entry for the controller.
   - **Controller** — Put the verified remote fingerprints together in one `clipboard_peers` array. Keep the existing outgoing clients and screen positions. A remote needs no permission to control the keyboard machine for clipboard return.
   - Clipboard access is separate from input permission. Only use fingerprints verified on the other device. Clipboard text can contain secrets. If a fingerprint is missing, leave that pairing pending and finish the independent setup steps.

4. Leave `emulation_backend` unset for automatic selection on Hyprland. Check `test -w /dev/uinput` on the remote. This build prefers `uinput` for Super shortcuts and falls back to Wayland if unavailable. Report any explicit override or permissions issue. See [uinput permissions](README.md#uinput-permissions) before changing system access.

5. Use the existing launch method and preserve its arguments. Avoid starting a second daemon.
   - For an existing systemd user service, create a user drop-in that resets `ExecStart=` and sets `ExecStart=%h/.local/bin/lan-mouse-omarchy daemon`, preserving any custom flags before `daemon`. Run `systemctl --user daemon-reload` and restart the service. Preserve its enablement state.
   - For a desktop launcher or autostart, use a user-local override pointing to the absolute path of the custom executable. Start the custom GUI in the active Hyprland session. For manual use, launch `"$HOME/.local/bin/lan-mouse-omarchy"` directly.
   - If the desktop session is unavailable, report the pending launch. The daemon needs access to the user's Wayland session.

## Verify and report

Check the running daemon's executable with `readlink -f /proc/PID/exe`, substituting its PID. Run `"$HOME/.local/bin/lan-mouse-omarchy" cli list` to check IPC. An empty client list is normal on a receive-only machine. Check the startup logs for the capture and emulation backends. Report the hostname, public fingerprint, commit, version, executable path, backends, backup and any pending checks.

Once both machines run this branch and have each other's clipboard fingerprints, restart both daemons. Cross the screen edge and test Super+1, both Shift keys, Caps Lock and Shift+Caps Lock (Compose on stock Omarchy). Check for stuck keys after returning. Copy harmless multiline text, cross and paste, then copy different text on the remote and return to paste. Sharing happens on screen crossings and supports up to 64 KiB of UTF-8 plain text per direction. Images and files are excluded.

## Roll back

Stop the custom instance. Restore the saved config, launch settings and any previous custom binary. Remove only the overrides created during setup. Reload the systemd user manager if applicable and restart the original installation using its previous launch method. Verify the running executable again.
