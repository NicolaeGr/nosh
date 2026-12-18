# Styling

nosh loads its built-in stylesheet first, then the user stylesheet at `$XDG_CONFIG_HOME/nosh/style.css`.

## The user stylesheet

The file is created on first start and holds only comments. The built-in stylesheet always stays loaded below it, so write only the rules you want to add or change:

```css
.Bar {
  background: rgba(0, 0, 0, 0.55);
}

.MenuItem {
  border-radius: 6px;
}
```

Your rules win over every built-in rule for the same property, also when the built-in selector is more specific. Keep selectors narrow: a bare `button` rule changes every button in the shell.

Files from older versions begin with a `/* nosh:builtin-styles */` marker. It is now an ordinary comment and you can delete it.

The file is checked each time a menu opens and loaded again when it changed. Parse errors are logged with the file name and line.

The built-in rules use GTK named colors such as `@theme_bg_color` and `@accent_bg_color`. You can redefine those colors in the same file:

```css
@define-color accent_bg_color #1e66f5;
```

## Per-menu stylesheets

A menu stylesheet lives at `$XDG_CONFIG_HOME/nosh/menus.d/<id>.css` and is re-read when that menu opens.

The provider is added to the whole display, so scope rules with the menu class `.menu-<id>`:

```css
.menu-wallpapers .MenuItem {
  border-radius: 8px;
}

.menu-wallpapers .MenuItemTitle {
  font-weight: 600;
}
```

The file name is the menu id. One TOML file can define several menus, and each one still gets its own CSS file by id.

## Class names

These are the classes worth targeting.

Bar:

- `.Bar`
- `.BarRoot`
- `.Island`
- `.IslandStart`, `.IslandCenter`, `.IslandEnd`

Menus:

- `.MenuRoot`
- `.MenuSearch`
- `.MenuItem`, `.MenuItemRow`
- `.MenuItemTitle`, `.MenuItemDescription`, `.MenuItemBadge`, `.MenuItemMedia`
- `.MenuItemDisabled`
- `.MenuError`

Notifications:

- `.NotificationsContainer`
- `.NotificationCard`

Quick settings:

- `.QuickSettingsBackground`, `.QuickSettingsCard`
- `.QuickSettingsSettings`, `.QuickSettingsSession`
- `.QuickToggle`, `.QuickToggleButton`, `.QuickToggleIcon`, `.QuickToggleName`, `.QuickToggleStatus`
- `.QuickSlider`, `.SliderBlock`, `.SliderIcon`, `.SliderValue`

Settings window:

- `window.Settings`, `.SettingsContent`, `.SettingsHeading`, `.SettingsStatus`
- `.SettingsReload`, `.SettingsCancel`, `.SettingsSave`

Centre panel:

- `.CenterPanelBackground`, `.CenterPanelCard`
- `.CenterPanelClock`, `.CenterPanelDate`
- `.CenterPanelMedia`, `.CenterPanelNotificationList`
- `.CalendarGrid`, `.CalendarDay`
- `.FeedSection`, `.FeedCard`, `.FeedGraph`, and the rest of the [panel feed](panel-feed.md#styling) classes

Lock screen:

- `.LockBackground`, `.LockCard`
- `.LockClock`, `.LockDate`
- `.LockPassword`, `.LockError`

Power menu and polkit:

- `.PowerMenuBackground`, `.PowerCard`, `.PowerAction`
- `.PolkitBackground`, `.PolkitCard`

The full list is in `crates/nosh-ui/resources/`, split by surface.
