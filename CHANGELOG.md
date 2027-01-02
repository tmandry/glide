# Changelog

## [0.2.20](https://github.com/tmandry/glide/compare/v0.2.19...v0.2.20) (2027-01-02)


### Features

* Add position and size options to toggle_window_floating ([5526866](https://github.com/tmandry/glide/commit/5526866752889a1e676d3302b84ac9e32311052d))
* Add position and size options to toggle_window_floating ([b1bde4b](https://github.com/tmandry/glide/commit/b1bde4b3e4fa08c4c227e057e09682256aa3259d))
* Enable interactive labeled group bars by default ([3e82a5a](https://github.com/tmandry/glide/commit/3e82a5a9ca64ed9fc615381342dbc8edac2b385c))
* Move new group bar settings out of experimental ([32aa6d7](https://github.com/tmandry/glide/commit/32aa6d78b70eb898ff60c370d5dc054b03c03019))


### Bug Fixes

* Allow 10s to register AX notifications after startup ([5bf82ea](https://github.com/tmandry/glide/commit/5bf82eaf332ac183eba398e298a051edacd0958d))
* Clean up stale floating state on window and app close ([8a75fec](https://github.com/tmandry/glide/commit/8a75fecf28d0d80eb445d903e512f2c6ea01aa9a))
* Clear known_apps when app thread initialization fails ([dc5b3ec](https://github.com/tmandry/glide/commit/dc5b3ec407e7a8d84b2293eb95ca8fdee2419c3a))
* Draw dragged group bar tab over displaced tabs ([cddbf2a](https://github.com/tmandry/glide/commit/cddbf2a7f80cc824e092c9cffa3085b14b507507))
* Ignore stale focus reports from superseded raises ([8658625](https://github.com/tmandry/glide/commit/86586252b8211465c3d57fdd9349c2585b68f1b8))
* Keep thin glass group bars at their configured size ([31da3a3](https://github.com/tmandry/glide/commit/31da3a312b58c63233ec4de911a54dadb15c073b))
* Prevent toggle_focus_floating from getting stuck after a floating app quits ([80f81bd](https://github.com/tmandry/glide/commit/80f81bddba12138c17dba4aad311646795766184))
* Reconcile focus when raise focus target is missing ([9210c76](https://github.com/tmandry/glide/commit/9210c76df4fd0e9f29993ca3c2c9c997b4bda934))
* Recover apps whose AX registration times out during launch ([633813c](https://github.com/tmandry/glide/commit/633813c393deb208977a40b1f3b8350704de6bde))
* Restore selection when a raise is cancelled before app activation ([f6838c5](https://github.com/tmandry/glide/commit/f6838c5a50ab4efa00a84259afdd4badf0fb7fb8))
* Use non-activating panels and respect configured thickness for group bars ([2b10911](https://github.com/tmandry/glide/commit/2b10911cf855dd77462e5314c0724b86526f75c8))
* Use non-activating panels for group bars ([9e3f2f5](https://github.com/tmandry/glide/commit/9e3f2f58f468c231cefe7ae67a02b92cc1db9799))


### Improvements

* Make group bars thicker when their tabs are labeled ([9f6903f](https://github.com/tmandry/glide/commit/9f6903fd304d9895f6983d39a2805951a0ce1ecb))
* Show where a dragged tab will land ([ac7fde2](https://github.com/tmandry/glide/commit/ac7fde21e1e690dd09968b2586cf3c81c767af4e))
* Start group bar animation immediately on tab click ([3fc6665](https://github.com/tmandry/glide/commit/3fc66655bed426f4ae04ef0b35c27f8894201adc))


### Documentation

* Clarify when to skip PR release blurbs ([bfb16c4](https://github.com/tmandry/glide/commit/bfb16c408c52574c9ab16f05d8b3dc944a201155))
* Preserve original voice in ARCHITECTURE.md and CONTRIBUTING.md ([d15569c](https://github.com/tmandry/glide/commit/d15569ce94e9b775bf20ce37b4dc709aa4805a16))
* Refine ARCHITECTURE.md, CONTRIBUTING.md, and agents.md ([dba8642](https://github.com/tmandry/glide/commit/dba8642863773fcfd3fa12f44f94dd85d57f4347))
* Tighten comment guidelines in agents.md ([f5d9f0a](https://github.com/tmandry/glide/commit/f5d9f0a2d1756eed9d9ce639fb321796545c9669))
* Tighten comment guidelines in agents.md ([fbc7bf7](https://github.com/tmandry/glide/commit/fbc7bf72e2df6813053e23bcafea2bfb1d3b0fa6))
* Trim off-topic and redundant details in ARCHITECTURE.md ([eb04851](https://github.com/tmandry/glide/commit/eb048517c27025133cd90f5601d0a430f890e1b7))
* Update ARCHITECTURE.md, CONTRIBUTING.md, and agents.md ([f7b6055](https://github.com/tmandry/glide/commit/f7b6055e57d46dce701435be24010c366ed3968c))

## [0.2.19](https://github.com/tmandry/glide/compare/v0.2.18...v0.2.19) (2026-12-09)

This release adds left/right modifier key bindings, a menu bar warning when
macOS Secure Input pauses your shortcuts, and experimental interactive group
bars with window titles, app icons, and Liquid Glass styling. It also improves
reliability around Mission Control, focus-follows-mouse, group bar visibility,
and log rotation.

### Features

* Bind hotkeys to only the left or right modifier key by adding `Left` or
  `Right` (for example, `"AltLeft + H"` or `"CmdRight + J"`), leaving the other
  side free for typing characters such as accented letters. See the
  [configuration reference](https://glidewm.org/reference/config#key-naming-conventions)
  for key names ([#313](https://github.com/tmandry/glide/pull/313)).
* Show a warning badge on the Glide menu bar icon and a "Shortcuts Paused by
  Secure Input…" menu item whenever macOS Secure Input blocks hotkeys, with an
  alert naming the app that likely enabled it and how to turn it off
  ([#314](https://github.com/tmandry/glide/pull/314)).
* Configure space between group bars and their windows with `gap` (default `0`)
  and adjust rounded corners with `corner_radius` (default `4`) under
  `[settings.group_bars]` ([#282](https://github.com/tmandry/glide/pull/282)).
* **Experimental:** Draw group bars with macOS Liquid Glass (or a translucent
  blur before macOS 26) by setting `style = "glass"` under
  `[settings.experimental.group_bars]`
  ([#282](https://github.com/tmandry/glide/pull/282)).
* **Experimental:** Click a group bar tab to focus its window, drag tabs along
  horizontal or vertical bars to reorder them, and click the hover close button
  on labeled tabs by setting `mouse = true` under
  `[settings.experimental.group_bars]`
  ([#283](https://github.com/tmandry/glide/pull/283),
  [#284](https://github.com/tmandry/glide/pull/284)).
* **Experimental:** Display window titles and app icons in tabbed and stacked
  group bars with `show_titles = true` and `show_icons = true` under
  `[settings.experimental.group_bars]` (best paired with a thicker bar such as
  `group_bars.thickness = 24`). Customize label, hover, and close-button colors
  in the same section ([#289](https://github.com/tmandry/glide/pull/289),
  [#284](https://github.com/tmandry/glide/pull/284)).

### Bug Fixes

* Stop switching Spaces after dragging the focused window to another Space in
  Mission Control, and avoid tiling windows opened during Mission Control onto
  the wrong Space ([#309](https://github.com/tmandry/glide/pull/309),
  [#291](https://github.com/tmandry/glide/issues/291)).
* Preserve a Space's layout and window order when exiting Mission Control onto
  another Space ([#333](https://github.com/tmandry/glide/pull/333)).
* Keep group bars hidden when a fullscreen window is active, and show them
  properly after switching Spaces or when a fullscreen window is in an
  unselected tab ([#334](https://github.com/tmandry/glide/pull/334)).
* Manage apps that launch or relaunch while the screen is locked
  ([#312](https://github.com/tmandry/glide/pull/312)).
* Detect and tile windows created while their app is inactive once they are
  activated or focused, instead of leaving them unmanaged until a Space switch
  or Mission Control refresh ([#332](https://github.com/tmandry/glide/pull/332)).
* Accept `Cmd` and `Command` as modifier names in key bindings, match
  overridden or disabled default bindings regardless of modifier spelling (such
  as `Option` and `Alt`), and report duplicate bindings as a configuration
  error ([#313](https://github.com/tmandry/glide/pull/313)).
* Stop held keyboard shortcuts from sending repeated keystrokes to the focused
  app ([#313](https://github.com/tmandry/glide/pull/313)).
* Prevent focus-follows-mouse, scrolling, and keyboard shortcuts from stopping
  until a restart when macOS disables Glide's input tap after a timeout
  ([#288](https://github.com/tmandry/glide/pull/288),
  [#313](https://github.com/tmandry/glide/pull/313)).
* Keep the pointer on the moved window or container after `move_node` when
  `mouse_follows_focus` is enabled, and ignore focus-follows-mouse over windows
  while they are still animating
  ([#272](https://github.com/tmandry/glide/pull/272)).
* Remove the redundant outer container when closing a window leaves a single
  container or group at the top level of a Space
  ([#259](https://github.com/tmandry/glide/pull/259)).
* In the experimental scroll layout, fix mouse edge resizing applying changes
  twice and scroll the viewport to keep a resized column in view after dragging
  finishes ([#279](https://github.com/tmandry/glide/pull/279)).

### Improvements

* Write server logs to `~/Library/Logs/Glide/glide.<date>.log` with daily
  rotation keeping the last 3 files, and include timestamped panic reports in
  the same log instead of separate unbounded files in `/tmp`
  ([#285](https://github.com/tmandry/glide/pull/285)).
* Show Glide's parachute icon in alert dialogs when running outside the app
  bundle, such as builds from Cargo or Nix
  ([3ecdb8f](https://github.com/tmandry/glide/commit/3ecdb8fc0d843582d71520f5be597568d43c2ec1)).

## [0.2.18](https://github.com/tmandry/glide/compare/v0.2.17...v0.2.18) (2026-11-04)

This release improves reliability when using Mission Control, moving windows
between Spaces, and dragging tabs between windows. It also adds customizable
group bar colors and enables self-updates.

### Features

* Customize group bar colors, opacity, and border width under
  `[settings.group_bars]`, with separate colors for focused and inactive groups.
  Colors accept `"#RRGGBB"` or `"#RRGGBBAA"`. For example, set
  `selected_color = "#0080FF"` and `border_width = 0.5`, then run
  `glide config update` to apply changes without restarting
  ([#276](https://github.com/tmandry/glide/pull/276)).
* Self-updates are now enabled for Glide 0.2.16 and later. Install available
  updates from the Glide status menu, or use `glide update check` and
  `glide update install`
  ([#274](https://github.com/tmandry/glide/pull/274)).

### Bug Fixes

* Recognize Mission Control, App Exposé, and Show Desktop on macOS 27. Finish
  running window animations when they open and wait until they close to
  rearrange windows, including in scrolling layouts
  ([#269](https://github.com/tmandry/glide/pull/269),
  [a76067a](https://github.com/tmandry/glide/commit/a76067a6022cd73aed296e6e282ce1bedba5d1cd),
  [0e9d2ad](https://github.com/tmandry/glide/commit/0e9d2ad5b3d4ad4f585bb7d5d45a99aad9aa9878)).
* Keep windows in the correct Space when switching Spaces or using Mission
  Control, including newly detected windows belonging to fullscreen apps
  ([42f168c](https://github.com/tmandry/glide/commit/42f168c33e31572a894ddd6ec08d9b0605d10eb4),
  [256fa9f](https://github.com/tmandry/glide/commit/256fa9f8288913fa1201570f5e6480ad2f545b1b)).
* Avoid rearranging windows mid-drag when moving a browser tab between windows
  or dragging a window between Spaces
  ([#275](https://github.com/tmandry/glide/pull/275),
  [01cc25a](https://github.com/tmandry/glide/commit/01cc25a4f6aa93bb45a2844c7c5c4b0b09d0ebe7)).
* Preserve closed-window detection during long sessions with apps such as
  Safari and 1Password that repeatedly report the same windows
  ([#267](https://github.com/tmandry/glide/pull/267)).
* Show startup permission prompts and configuration errors in front of other
  apps on every Space, including fullscreen Spaces, so they are visible when
  Glide starts at login ([#268](https://github.com/tmandry/glide/pull/268)).


## [0.2.17](https://github.com/tmandry/glide/compare/v0.2.16...v0.2.17) (2026-10-27)

This release makes your workspace more resilient by saving layout changes as
they happen. It also adds easier resizing controls and improves layouts on
portrait displays.

### Features

* Glide now saves your layout and enabled Spaces as they change, so they can be
  restored after a crash or forced quit during the same login session
  ([3a227c4](https://github.com/tmandry/glide/commit/3a227c4d99b6919ddac857c539e94bdca48c2696)).
* Press **Alt+Ctrl+0** to divide every container on the current Space evenly,
  undoing any manual resizing ([#238](https://github.com/tmandry/glide/pull/238)).
* Press **Alt+Ctrl+=** or **Alt+Ctrl+-** to grow or shrink the focused window
  along its container's axis. The same two keys work in rows, columns, and
  tabbed or stacked groups ([#239](https://github.com/tmandry/glide/pull/239)).
* New layouts now adapt to the display: windows sit side by side on landscape
  displays and stack vertically on portrait displays
  ([#242](https://github.com/tmandry/glide/pull/242)).

### Bug Fixes

* Leave native macOS fullscreen Spaces unmanaged, so other windows opened there
  float instead of becoming hidden in a layout behind the fullscreen window
  ([#257](https://github.com/tmandry/glide/pull/257)).
* Remove a leftover group bar after the last window on a Space closes, while
  preserving the Space's portrait or landscape orientation
  ([#258](https://github.com/tmandry/glide/pull/258),
  [08468f7](https://github.com/tmandry/glide/commit/08468f7b070a97a27b8154836bb1ed1dc61b2655)).
* Avoid creating and observing Glide's own windows when group bars are disabled
  ([#254](https://github.com/tmandry/glide/pull/254)).

## [0.2.16](https://github.com/tmandry/glide/compare/v0.2.15...v0.2.16) (2026-09-28)

This release makes it easier to restart and update Glide without losing your
workspace. It also adds a new layout command and fixes a crash on macOS 27.

### Features

* Glide now saves your layout and enabled Spaces when you quit, then restores
  them the next time it starts during the same login session. Run
  `glide launch --no-restore` to start fresh once, or set `auto_restore = false`
  under `[settings]` to start fresh by default ([e715fec](https://github.com/tmandry/glide/commit/e715fec0e853ac5daa0ccfff3b5c904797898f13), [c40d9bd](https://github.com/tmandry/glide/commit/c40d9bd2de52e17072a25958b7acff37fcd92ddc)).
* Install available updates from the Glide status menu or with
  `glide update check` and `glide update install`. Glide restarts automatically
  with your workspace restored ([d860272](https://github.com/tmandry/glide/commit/d86027265d049abae962ce766cdf2f8e4165af43), [da88e91](https://github.com/tmandry/glide/commit/da88e91d33f6ef0bcf88a6dd4c9894e583665b8d)).
* Bind `toggle_orientation` to a key to switch a container between horizontal
  and vertical layouts, or a group between tabbed and stacked layouts
  ([#237](https://github.com/tmandry/glide/pull/237)).
* Use `glide version` to show both the installed CLI version and the version of
  the running Glide server ([f1171a8](https://github.com/tmandry/glide/commit/f1171a80aecefd48e14b20ea1d87450687e3329c)).

### Bug Fixes

* Prevent a crash on macOS 27 when using Mission Control to add or remove a
  Space ([#248](https://github.com/tmandry/glide/issues/248)).
* Fix the Space toggle becoming stuck after changing the `default_disable`
  setting ([be72d69](https://github.com/tmandry/glide/commit/be72d695fbafbe0227cfcabec3e8ea5b2dcfd16b)).

## [0.2.15](https://github.com/tmandry/glide/compare/v0.2.14...v0.2.15) (2026-08-09)

When a window is floated, Glide now remembers the original size and position of the window. This release brings a ton of reliability improvements for when windows move between spaces and screens, focus changes, and windows are resized or floated. It also improves compatibility with certain apps.

### Bug Fixes

* Preserve Glide's default key bindings when a configuration file omits the `[keys]` section ([#222](https://github.com/tmandry/glide/pull/222)).
* Detect windows from Android Studio, Microsoft Teams, Xcode, and other apps that finish initializing after Glide is already running ([8af4257](https://github.com/tmandry/glide/commit/8af42576cb2168897764b0fd8d48404ab350a78f), [3c0b655](https://github.com/tmandry/glide/commit/3c0b6555da4963ca67a08a33b8c32d84dfb94fab)).
* Classify windows correctly when they enter a space, and leave off-screen windows unassigned until their screen is known ([9e94dfd](https://github.com/tmandry/glide/commit/9e94dfd12ae6d2c3d5c4e3d478366fe6f7154feb), [6be2c43](https://github.com/tmandry/glide/commit/6be2c43f29aa75bb90237c7b47119c9d6b61b502)).
* Improve focus and stacking reliability when apps raise or reorder windows, including preventing focus-follows-mouse from dismissing Spotlight ([#231](https://github.com/tmandry/glide/issues/231)).
* Avoid fighting mouse-driven window resizing and eliminate oscillation between adjacent windows ([#227](https://github.com/tmandry/glide/issues/227)).
* Keep layout commands available when no window is focused ([81c92db](https://github.com/tmandry/glide/commit/81c92db7e9d565d35593b19f582faa85833c2bce)).
* Keep the status menu targeting the focused space and retry inconsistent screen updates that could leave its toggle stale ([e172f5a](https://github.com/tmandry/glide/commit/e172f5af969208153eadd53040876655c879f44a), [415c6f3](https://github.com/tmandry/glide/commit/415c6f3428bc8a15f0d724df647af0e2c5d6f038)).
* Stop repeatedly applying a window frame when an app keeps undoing it ([e1a0bf6](https://github.com/tmandry/glide/commit/e1a0bf6d75f550944a4c61875d28a3225348a98a)).

### Improvements

* Restore a window's original position and size when it becomes floating ([f92ecf2](https://github.com/tmandry/glide/commit/f92ecf2e2cd1e6cfc715ffa7ccbb10dba6fbeff4)).

## [0.2.14](https://github.com/tmandry/glide/compare/v0.2.13...v0.2.14) (2026-07-09)

This release adds window rules to auto-float windows, pause/resume commands, and better multi-screen support.

### Features

* Add window rules to control floating per app or window ([c5d6953](https://github.com/tmandry/glide/commit/c5d6953))
* Add `pause` and `resume` commands to suspend window management ([b177ea7](https://github.com/tmandry/glide/commit/b177ea7))
* Support dragging windows between screens with the mouse ([5933e8b](https://github.com/tmandry/glide/commit/5933e8be85184999ed90308db268cf16447edb46))

### Bug Fixes

* Don't bury a floating window picked using mission control ([553f905](https://github.com/tmandry/glide/commit/553f905693cac8b3c2519b4c7bac3a3c7e0f7684))
* Fix windows being lost or unresponsive after moving them to another screen ([9a55157](https://github.com/tmandry/glide/commit/9a55157d4ec8073fcfb2effac17aa51da5b2868f))

### Improvements

* **config:** Key bindings now accept "Option" in addition to "Alt" ([1801164](https://github.com/tmandry/glide/commit/1801164d688eda5ff51a7c3e559fbe8b5890faa2))
* **config:** Key bindings now work with remapped keys from Karabiner-Elements and Raycast ([3bb88a6](https://github.com/tmandry/glide/commit/3bb88a6))

### Documentation

* Document "Displays have separate Spaces" requirement ([ddd09fc](https://github.com/tmandry/glide/commit/ddd09fcb461a0b6f6836cbdeebcf6e6593a810cb))


## [0.2.13](https://github.com/tmandry/glide/compare/v0.2.12...v0.2.13) (2026-06-06)

After a short hiatus, we're back with the next release of Glide. This release brings better performance, robustness, and a few new commands.

### Features

This release adds three new commands you can bind to keys:

* `focus_next` and `focus_prev` for cycling between windows in the current layout ([#183](https://github.com/tmandry/glide/issues/183)) ([479f270](https://github.com/tmandry/glide/commit/479f270cc37d13376cad176ec179f8298566b2c9))
* `exec_cmd` keybind for running arbitrary commands ([af7878c](https://github.com/tmandry/glide/commit/af7878c4828e63d643fc7aafea279984ad8ee0da))

### Performance Improvements

Animations are now *much* more responsive. Some apps are slow to animate their windows, which can lead to a backlog of frames; this has been solved by always skipping to the latest frame. Additionally, animations no longer queue up behind each other, instead starting immediately.

* Skip stale animation frames when an app is slow to respond ([94fba24](https://github.com/tmandry/glide/commit/94fba2440a91aaa72e342b74a640de58a3586465))
* Run layout animations asynchronously ([2f5ebae](https://github.com/tmandry/glide/commit/2f5ebaebbfdb1c999619a9b0dea7a83b9ff1ced8))

### Improvements and Bug Fixes

Support for windows spanning multiple spaces was improved. These are no longer allowed to disturb the layout window ordering.

* Surface reordered top-layer windows on space change ([3b8cb41](https://github.com/tmandry/glide/commit/3b8cb419a5bc8cb746094495b378b3f0d7015e94))
* Fix a bug where windows moved between screens sometimes had the wrong size ([644e473](https://github.com/tmandry/glide/commit/644e473be16038487a2f78b3ebff5af8181acc60))


## [0.2.12](https://github.com/glide-wm/glide/compare/v0.2.11...v0.2.12) (2026-03-23)


### Bug Fixes

* Fix an issue where focus-follows-mouse would sometimes focus windows underneath the current tab ([2b1360f](https://github.com/glide-wm/glide/commit/2b1360febd068fbf93d69400220e744a8fa60881))
* Fix an issue where Firefox windows and some others would not move correctly, or would animate even when animations were disabled ([6f70a2d](https://github.com/glide-wm/glide/commit/6f70a2db1f896d246fd7eba9cfa15eb41154468c))
* Don't manage Firefox picture-in-picture windows ([adaad2f](https://github.com/glide-wm/glide/commit/adaad2fb724df1f73ade42fbee3870c99b33fb37))
* Emacs Mac windows should now be correctly managed ([#162](https://github.com/glide-wm/glide/issues/162)) ([eb3bf6a](https://github.com/glide-wm/glide/commit/eb3bf6a47dda9c47cdcdd1726ba80932d478b10c))

### Experimental Features

* Scrolling layout, inspired by niri ([#129](https://github.com/glide-wm/glide/issues/129)) ([d39b04b](https://github.com/glide-wm/glide/commit/d39b04bf1f80ae22fbf742b858dd231873896e16))

### Documentation

* Clarify keycodes are independent of keyboard layout ([02bdb13](https://github.com/glide-wm/glide/commit/02bdb13159c525c0d1197d9d91650d4e2a89d302))


## [0.2.11](https://github.com/glide-wm/glide/compare/v0.2.10...v0.2.11) (2026-02-19)


### Bug Fixes

* **config:** `~/.config/glide/config.toml` is now correctly found ([ce2ad5e](https://github.com/glide-wm/glide/commit/ce2ad5e3050452c02e106f40b15475dc5ab510fb))

### Documentation

* development: Add ARCHITECTURE.md ([d0560d3](https://github.com/glide-wm/glide/commit/d0560d3972e0f11c8e8ea79d841a68c8033ae0a1))


## [0.2.10](https://github.com/glide-wm/glide/compare/v0.2.9...v0.2.10) (2026-02-16)


### Bug Fixes

* Jetbrains IDE windows are now correctly managed ([#144](https://github.com/glide-wm/glide/issues/144)).

### Documentation

* Many improvements to documentation, including new [Layout examples](https://glidewm.org/guides/layout-examples/) and [Keyboard-centric setup](https://glidewm.org/guides/keyboard-centric-setup/) pages.


## [0.2.9](https://github.com/glide-wm/glide/compare/v0.2.8...v0.2.9) (2026-02-02)

This release adds the ability to add key bindings to the default set instead of replacing it. Note that this may become the default in the future.

You can also set any default key binding to `"disable"` to disable it.

```toml
[settings]
default_keys = true

[keys]
# Use ⎇- for horizontal split instead of ⎇=
"Alt + Minus" = { split = "vertical" }
"Alt + Equal" = "disable"
```

### Features

* **config:** Add settings.default_keys to include default key bindings ([945cd42](https://github.com/glide-wm/glide/commit/945cd42d241a6071e8055945a9216377b49c6177))
* **config:** Disable default key bindings by setting to "disable" ([a454cbc](https://github.com/glide-wm/glide/commit/a454cbc0e4ed9434002342ef4e6b931bd2e56ec5))

### Bug Fixes

* **config:** Fix server crash on `glide config update` ([6e1ca5c](https://github.com/glide-wm/glide/commit/6e1ca5c9c0fd1e175d947e21daceb2977f502669))

### Improvements

* **config:** Change preferred config path to ~/.config/glide/glide.toml ([#108](https://github.com/glide-wm/glide/issues/108)) ([4c8e94e](https://github.com/glide-wm/glide/commit/4c8e94eedb27ccbe06ecc58467afea2dd9f9b13e))


## [0.2.8](https://github.com/glide-wm/glide/compare/v0.2.7...v0.2.8) (2026-01-26)


### Features

* **spaces:** Integrate with mission control ([23619b3](https://github.com/glide-wm/glide/commit/23619b312398e867c56e22a50ffb319d4c322270)). Glide now updates its layouts correctly after using Mission Control to rearrange windows between spaces.


### Bug Fixes

* Don't cover floating windows with group bars ([3b90450](https://github.com/glide-wm/glide/commit/3b90450855f75466f269d222f05cea6f566e355a))
* **restore:** Remove terminated app windows from layout ([#115](https://github.com/glide-wm/glide/issues/115)) ([4334945](https://github.com/glide-wm/glide/commit/43349453e5916559a9278f15f23d2c25a375a7b8))


### Improvements

* **status:** Add Glide version number to status menu ([756cd0e](https://github.com/glide-wm/glide/commit/756cd0e0d6b6efce917764a13be3ed97887b0f6b))

## [0.2.7](https://github.com/glide-wm/glide/compare/v0.2.6...v0.2.7) (2026-01-24)

This version introduces a status icon to control Glide and see if it is running.

### Features

* Enable status icon by default ([0e7eb7d](https://github.com/glide-wm/glide/commit/0e7eb7db4d3261d1c9107915a144d02fd47bf3ab))
* **layout:** add resize window command ([#102](https://github.com/glide-wm/glide/issues/102)) ([e7f0492](https://github.com/glide-wm/glide/commit/e7f04927b94518e54301236fd74cd93fce47e4f6))
* **statusbar:** Add enable/disable and docs items  ([#96](https://github.com/glide-wm/glide/issues/96)) ([6823bda](https://github.com/glide-wm/glide/commit/6823bda9576c8f2c7fc4dcdb4d2772c002f9352d))


### Bug Fixes

* **group_bars:** Hide bars when Glide stops managing the space ([#111](https://github.com/glide-wm/glide/issues/111)) ([3fe9c32](https://github.com/glide-wm/glide/commit/3fe9c32b2929c17c93cfb796b6680d88b49834ef))
* **mouse:** Disable mouse_hides_on_focus if mouse_follows_focus is disabled ([7150ba5](https://github.com/glide-wm/glide/commit/7150ba5855436cf096b24148effaa59214fca34d))
* **mouse:** Hopefully fix a bug where the mouse cursor became invisible ([b21c5a0](https://github.com/glide-wm/glide/commit/b21c5a0ef4439b774a5add9714d6839d63ffd1dc))

## [0.2.6](https://github.com/glide-wm/glide/compare/v0.2.5...v0.2.6) (2026-01-16)


### Bug Fixes

* **cli:** Don't require server for `glide config verify` ([96c80cc](https://github.com/glide-wm/glide/commit/96c80cc6df8b723d65c5813a5823a715d1ac03de))
* **cli:** Report key parsing errors without panicking ([0f7c809](https://github.com/glide-wm/glide/commit/0f7c809a6dbf3b17ca1bfb9f1a8439752e457b51))
* Don't panic on show_timing command ([999dcdf](https://github.com/glide-wm/glide/commit/999dcdf38fd7aa6044b368504be0f925a5b7d0ce))

### Improvements

* **config:** Remove useless developer commands from default config ([dcb9053](https://github.com/glide-wm/glide/commit/dcb90533f3723c5949f71b601118a30739b1ca19))

### Experimental Features

* **status_icon:** Disable color by default ([266f74e](https://github.com/glide-wm/glide/commit/266f74e953ec35c35250b5ca2fecfab29cdea367))
* **status_icon:** space_index config now enables the space number ([3c01d93](https://github.com/glide-wm/glide/commit/3c01d934ffa0d939b59738d7dd34e4754e4d9e96))
* **status_icon:** Add menubar menu with initial `quit` ([#88](https://github.com/glide-wm/glide/issues/88)) ([d6b1874](https://github.com/glide-wm/glide/commit/d6b1874a5a56d2a1bd66204d79f3af1143cd688b))

## [0.2.5](https://github.com/glide-wm/glide/compare/v0.2.4...v0.2.5) (2026-01-13)


### Features

* **cli:** Add --restore option to `glide launch` ([b5cb685](https://github.com/glide-wm/glide/commit/b5cb685aea0d0a95ad074e74055a99a8eb8807c8))
* **cli:** Add service install/uninstall commands ([1663481](https://github.com/glide-wm/glide/commit/16634819dc5d50a4a5a84df36423f5c19c3f46be))
* **cli:** Add `--config` flag for custom config path support ([#79](https://github.com/glide-wm/glide/issues/79)) ([24f132b](https://github.com/glide-wm/glide/commit/24f132b22ad58cb964054e248f987c220532a7c3))

### Bug Fixes

* **layout:** Ensure fullscreen windows respect `outer_gap` configuration ([#80](https://github.com/glide-wm/glide/issues/80)) ([54af546](https://github.com/glide-wm/glide/commit/54af546128a1bd6819618bc90a07b5ec6665b856))

### Improvements

* **cli:** Add help text for config subcommands ([bb3a1a4](https://github.com/glide-wm/glide/commit/bb3a1a4edb4525821608b19ec9be60a14f4b99da))

### Developer Tools

* Add `app run` devtool command to run the app actor ([f6d4f14](https://github.com/glide-wm/glide/commit/f6d4f1453846ce6802e7693154b5edc148c5cc62))
* Make exec_cmd warning more precise ([e57a86b](https://github.com/glide-wm/glide/commit/e57a86b734ec13facc7c40addf71bbedb78e26c1))

### New Contributors

* @y3owk1n made their first contribution in https://github.com/glide-wm/glide/pull/79


## [0.2.4](https://github.com/glide-wm/glide/compare/v0.2.3...v0.2.4) (2026-01-12)


### Bug Fixes

* **cli:** Ensure `glide launch` works behind a symlink ([7cd9d3e](https://github.com/glide-wm/glide/commit/7cd9d3e1b325c6335c129649e7c72b6e0287ff7b))


### Improvements

* **cli:** Add --version flag ([f56a946](https://github.com/glide-wm/glide/commit/f56a946ba8a88eb79655ff0aca7525faa129a456))

## 0.2.3 (2026-01-12)

### What's Changed
* feat(cli): Add `glide launch` command by @tmandry in https://github.com/glide-wm/glide/pull/69


**Full Changelog**: https://github.com/glide-wm/glide/compare/v0.2.2...v0.2.3

## 0.2.2 (2026-01-10)

### What's Changed
* layout: Add configurable inner/outer gaps around windows by @intergrav in https://github.com/glide-wm/glide/pull/63

### New Contributors
* @intergrav made their first contribution in https://github.com/glide-wm/glide/pull/63

**Full Changelog**: https://github.com/glide-wm/glide/compare/v0.2.1...v0.2.2

## [0.2.1](https://github.com/glide-wm/glide/compare/v0.2.0...v0.2.1) (2026-01-09)


### Bug Fixes

* **app:** Display error instead of panicking on invalid config ([1ef2a23](https://github.com/glide-wm/glide/commit/1ef2a23fe1964c10b185163a6f83f572d1cd31f5))
* **cli:** Don't panic when config file is missing ([9fbbf21](https://github.com/glide-wm/glide/commit/9fbbf2170281caf1f355f19512ddeaf6932ad82d))

## [0.2.0](https://github.com/glide-wm/glide/compare/v0.1.1...v0.2.0) (2026-01-08)


### ⚠ BREAKING CHANGES

* Disable exec_cmd unless a cargo feature is enabled
* group_indicators config was renamed to group_bars

### Features

* Introduce glide cli ([5980f91](https://github.com/glide-wm/glide/commit/5980f9196157bb601b444c111d38154baef5a5e9))
* **client:** Add "config update" command ([1e6176f](https://github.com/glide-wm/glide/commit/1e6176f528327dc90ddbe616929b406c7b13c42d))
* **client:** Add "config update --watch" ([82bbaf1](https://github.com/glide-wm/glide/commit/82bbaf196b173f9df8e51248ff6c58f304b336c2))
* **client:** Add "config verify" ([864c3cd](https://github.com/glide-wm/glide/commit/864c3cdc5d30f3cf4e09541e044a43252be724ed))


### Bug Fixes

* Disable exec_cmd unless a cargo feature is enabled ([5a22894](https://github.com/glide-wm/glide/commit/5a228943f14276427994a832482ff9dc0a499117))

## [0.1.1](https://github.com/glide-wm/glide/compare/v0.1.0...v0.1.1) (2026-01-05)

### Bug Fixes

* **config:** Some config values were being ignored ([18abdbd](https://github.com/glide-wm/glide/commit/18abdbd7a4a71257cc7c27ac2f30bf3b61686ee6))
* **reactor:** Don't panic on windows unknown to accessibility ([f030120](https://github.com/glide-wm/glide/commit/f0301207d03fe68a5140d8da48d4f70df868d69d))

## 0.1.0 (2026-01-04)

This is the first official release of Glide, a tiling window manager for macOS.

Glide is inspired by Sway and i3 on Linux. Features include:

* Spaces support
* Keyboard-based navigation
* Tiled and untiled windows
* Tabbed and stacked groups with navigation bars
* Enable/disable on individual spaces
* Text based config
* Animations

For a better idea of what Glide can do, have a look at the [default config].

[default config]: https://github.com/glide-wm/glide/blob/3cc588bdd22cf65dc33c4e5a3afe4e6b840c41f9/glide.default.toml
