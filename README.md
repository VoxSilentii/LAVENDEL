# LAVENDEL

A lightweight live wallpaper app for Windows.

LAVENDEL lets you use your favorite videos and images as desktop wallpapers. Set different wallpapers for each monitor, adjust playback settings and let them run quietly in the background.

## Features

- Video and image wallpapers
- Multiple monitor support
- Individual settings for each monitor
- Wallpaper scaling and positioning
- Audio control and automatic pause rules
- Steam Workshop video import
- Automatic startup with Windows
- English and Russian interface

## Supported formats

**Images:** JPG, JPEG, PNG, BMP, WebP, TIF, TIFF

**Videos:** MP4, WebM, MKV, MOV, M4V, WMV

## Getting started

Download the latest version from [GitHub Releases](https://github.com/VoxSilentii/LAVENDEL/releases/latest), run `LAVENDEL.exe` and you're ready to go.

LAVENDEL runs in the system tray. Left-click the icon to open settings or right-click it for quick controls.

## Steam Workshop

LAVENDEL can find wallpapers downloaded through Steam Workshop using Wallpaper Engine and import supported video wallpapers into its library.

Scene and Web wallpapers are not supported yet.

## Building

You'll need Rust, Visual Studio Build Tools (MSVC) and the Windows SDK.

```powershell
cargo build --release
cargo test
```

## Credits

LAVENDEL is based on [NJ-Wallpaper](https://github.com/NJ-Burrito/NJ-Wallpaper), originally created by [Nader Alzghoul](https://github.com/NJ-Burrito).

The original project attribution and MIT license are preserved. LAVENDEL is independently developed.

---

# LAVENDEL

Лёгкое приложение с живыми обоями для Windows.

LAVENDEL позволяет устанавливать любимые видео и изображения в качестве обоев рабочего стола. Можно назначить разные обои на каждый монитор, настроить их отображение и воспроизведение.

## Возможности

- Видео и изображения в качестве обоев
- Поддержка нескольких мониторов
- Отдельные настройки для каждого монитора
- Настройка масштаба и положения обоев
- Управление звуком и автоматическая пауза
- Импорт видео из Steam Workshop
- Автозапуск вместе с Windows
- Интерфейс на русском и английском языках

## Поддерживаемые форматы

**Изображения:** JPG, JPEG, PNG, BMP, WebP, TIF, TIFF

**Видео:** MP4, WebM, MKV, MOV, M4V, WMV

## Начало работы

Скачайте последнюю версию со страницы [GitHub Releases](https://github.com/VoxSilentii/LAVENDEL/releases/latest), запустите `LAVENDEL.exe` — и готово.

Приложение работает в системном трее. Левый клик по значку открывает настройки, правый — быстрое управление.

## Steam Workshop

LAVENDEL умеет находить обои, скачанные через Steam Workshop с помощью Wallpaper Engine, и импортировать поддерживаемые видео в свою библиотеку.

Scene- и Web-обои пока не поддерживаются.

## Сборка

Понадобятся Rust, Visual Studio Build Tools (MSVC) и Windows SDK.

```powershell
cargo build --release
cargo test
```

## Благодарности

LAVENDEL основан на [NJ-Wallpaper](https://github.com/NJ-Burrito/NJ-Wallpaper), первоначально созданном [Nader Alzghoul](https://github.com/NJ-Burrito).

Упоминание оригинального проекта и лицензия MIT сохранены. LAVENDEL развивается самостоятельно.
