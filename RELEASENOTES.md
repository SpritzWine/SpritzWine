<!--
Release notes are written on the feature branch, under the "unreleased" header at
the top. Cutting a release only replaces that header with the version (the
consumer tag, e.g. "SpritzWine 11.21-6") and starts a fresh unreleased section.
-->

# SpritzWine 11.21-7

Printing through the desktop portal grows up, and one audio regression in
Media Foundation is fixed.

## Changed

- **Print portal routing.** The Rust print dialog routes jobs through the
  XDG print portal with an approval step, and carries the portal's print
  reference through the spooler, so a job the portal rejects is aborted
  instead of left half-printed.
- **PostScript mismatches ask again.** When the chosen destination cannot
  take the PostScript a program produced, the dialog asks for the scope and
  a fresh destination rather than sending it anyway.

## Fixed

- **Last printed page.** Ending a document now completes the pending page
  first, so the final page is no longer dropped.
- **Audio valid bits in Media Foundation.** A media type without a
  samples-per-block attribute no longer zeroes the valid-bits field, which
  broke some PCM streams.

# SpritzWine 11.21-6

SpritzWine moves from Wine 11.13 to Wine 11.21: eight upstream releases, with
every SpritzWine feature carried across.

## Changed

- **Wine 11.21 base.** The consumer is the same tier set replayed onto
  `wine-11.21`. Nothing was dropped on the way.
- **Rust threadpool follows upstream.** `SetThreadpoolTimerEx` works
  (`TpSetTimerEx`), and idle pool, wait, timer and I/O threads now linger for
  60 seconds instead of exiting at once, as Wine 11.21 does: a thread exit
  runs TLS callbacks, which some copy protection does not survive.
- **DualSense pairing on the new container-ID scheme.** Wine now lets the PnP
  manager generate container IDs; the first DualSense pad of a model still
  gets the fixed ID its audio endpoint reports, so haptics pairing keeps
  working.

## Fixed

- **Audio clock with the QPC bypass.** Wine 11.21 started treating raw
  performance-counter ticks as 100 ns units, which is not true once the
  user-mode bypass is on. Stream position and capture timestamps are scaled
  by the reported frequency again, without the overflow the old conversion
  had after a few days of uptime.

# SpritzWine 11.13-5

Printing from a Windows app now looks and behaves like printing from any other
desktop app: the host's own print dialog, the host's own queues.

## New

- **Host print dialog.** `PrintDlg` and `PrintDlgEx` open the desktop's print
  dialog through the XDG print portal (`org.freedesktop.portal.Print`), the
  same mechanism sandboxed GTK apps and Firefox use. Printers, paper, copies,
  duplex and page ranges come from that dialog; the app is handed a
  "Desktop Print Dialog" printer whose new `PORTAL:` port delivers the finished
  document to the queue the user picked there. The desktop applies copies,
  collation and duplex itself; page ranges stay with the app, as they do for
  GTK apps. Works for 64-bit and 32-bit apps.
- **Never a lost job.** Apps that drive the dialog themselves (hooks, custom
  templates, property pages, the setup-only dialog) keep Wine's dialog. With
  no portal on the bus the dialog falls back to Wine's and the port delivers
  to the CUPS default queue; with neither, the spooled file is kept and
  logged. Opt out with `WINE_NO_PORTAL_PRINTDIALOG=1`.

## Changed

- **Bluetooth channel lookup without libbluetooth.** The SDP query behind
  `BT_PORT_ANY` RFCOMM connects is now done by SpritzWine itself (the
  `wine_bluetooth` crate, over a plain L2CAP socket), so `bluez-libs` is no
  longer needed at runtime. The whole lookup is bounded at 15 seconds, where
  the library call could block without limit.

## Known limitations

- The KDE portal backend ignores an app's wish to hide "Print to File" and
  always offers it; the file it writes is PostScript whatever name is given.
  The GTK backend honours both. The host dialog is not parented to the app
  window yet (same as the file chooser).

---

# SpritzWine 11.13-4

Bluetooth serial devices reachable from Windows apps, with no Linux-side
COM-port bridge.

## New

- **RFCOMM connections resolve their channel.** A Windows app that connects
  with `BT_PORT_ANY` and a service class now gets the channel from the
  device's SDP server, as on Windows; previously the connect failed. Needs
  `libbluetooth` at runtime, which the build image now carries.
- **Device discovery across all radios.** `BluetoothFindFirstDevice` with no
  radio handle enumerates every local adapter instead of failing, which is
  what device-scan dialogs call.

## Compatibility

- The device has to be paired once (`bluetoothctl`); unpaired links are
  dropped by firmware on first traffic.
