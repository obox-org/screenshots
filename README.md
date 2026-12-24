# screenshots (`screenshots.obox-org`)

PixPin-style screenshot, scrolling capture, annotation, screen/region recording, and AI OCR translation extension for **obox**, written in Rust (`runtime: "rust"`).

## Features
- **Region Screenshot & Crosshair Loupe (`Ctrl+Shift+A`)**: Interactive region crop with dimmed exterior mask, `W × H` pixel badge, and 4× RGB zoom magnifier.
- **PixPin Annotation & Pin-to-Top**: Select/move, rectangle, ellipse, arrow, pen, highlighter, mosaic/pixelate, numbered step badges (`1, 2, 3...`), text callout, undo/redo, floating **Pin-to-Top** window, copy image to clipboard, and PNG/JPG export.
- **Scrolling Long Screenshot (`Ctrl+Shift+S`)**: Manual or auto-interval multi-frame capture stitched with a pure-Rust vertical overlap PNG stitcher (`screenshots.stitchFrames`).
- **Screen & Region Recording (`Ctrl+Shift+R`)**: Full-screen or interactive rectangular region recording with configurable resolution (`720p` / `1080p` / source), FPS (`15` / `30` / `60`), and bitrate (`2.5` / `5` / `10 Mbps`), plus `.webm` export.
- **AI OCR & Translation (`Ctrl+Shift+T`)**: Uses obox's configured AI provider (`obox.ai.chat`) to extract text and translate screenshots into Chinese, English, Japanese, Korean, French, or German.
- **System Tray Menu & Global Shortcuts**: Registers editable global shortcuts and custom tray right-click menu entries automatically.

## Installation
Download the `.oix` package matching your OS/architecture from GitHub Releases and install it locally in **obox → Extensions → Install `.oix`**.
