# Standard player controls

Settings → Player → Controls → Player design and the in-player Controls
fold share one selector. Minimal remains the fresh default. Stored
Standard and legacy mpvControls choices use the existing settings loader.

The Standard bar puts a chapter and buffer track above the buttons.
The clock toggles elapsed/total and remaining. Live uses the common
rewind window and Go live. The volume slider yields space first at
narrow widths, then buttons scale down. The top-right collapse action
exits fullscreen or returns to the library with playback in mini mode.

Compared headless minimal-demo and minimal-live scenes with
controlsSkin=standard against Flutter's standard_controls.dart and
poland4000's controls_standard.rs. The two skins share the existing
Rune menus, queue chip, keyboard routing and action callbacks. Small
windows compact the controls instead of relying on fixed button sizes.
The Standard progress line hides with live video. Tests use synthetic
player state. Windows and real GPU playback remain unverified.
