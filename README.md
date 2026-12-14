# LAVENDEL

<p align="center"><img src="assets/logo-256.png" width="72" alt="LAVENDEL logo"><br><b>A live wallpaper for Windows, from your own pictures and videos.</b><br>
Free and open source (MIT)</p>

> **LAVENDEL is an independent derivative of [NJ-Wallpaper](https://github.com/NJ-Burrito/NJ-Wallpaper), the original project by [Nader Alzghoul (NJ-Burrito)](https://github.com/NJ-Burrito).** It is not the original project, and the original author did not make or endorse these changes.

## ⚡ Install

Download the latest `LAVENDEL.exe` from [GitHub Releases](https://github.com/VoxSilentii/LAVENDEL/releases/latest) and run it. It installs itself. To build from source instead, see below.

Building it needs Rust and the Visual Studio Build Tools with the MSVC C++ workload and the Windows SDK. Running it needs 64-bit Windows, and the WebView2 Runtime for the settings window (already present on most systems).

```powershell
cargo build --release
.\target\release\LAVENDEL.exe
```

The package name, install folder and data paths keep their original NJ-Wallpaper names on purpose, so existing installations remain compatible. The user-facing brand and the executable are LAVENDEL.

- It installs itself to `%LOCALAPPDATA%\NJ-Wallpaper` and starts.
- A newer copy run the same way replaces the installed one.
- To remove it: `LAVENDEL.exe /uninstall` stops it and removes autostart; the files stay in `%LOCALAPPDATA%\NJ-Wallpaper`.

### Replacing an existing NJ-Wallpaper install

Stop the running app, put `LAVENDEL.exe` in `%LOCALAPPDATA%\NJ-Wallpaper`, and start it again. The existing `%APPDATA%\NJ-Wallpaper\config.toml` and wallpaper library are left untouched.

## ✨ What it does

| | |
|---|---|
| 🎬 **Local wallpaper** | Your video (with its sound, if you want it) or a picture, behind the desktop icons. |
| 🖥️ **Every screen** | Each screen has its own wallpaper, fit (Fill, Fit, Stretch, Center, Tile, Span), zoom, background and sound. |
| 🧩 **Steam Workshop** | Wallpaper Engine items you already downloaded through Steam (Steam and Wallpaper Engine required). Videos can be imported into the library; scenes, web and application items are listed as unsupported. |
| ⏸️ **Playback rules** | When another app plays sound, is focused, maximised or full-screen, on battery, battery saver, or a locked or remote session: keep running, mute, pause or stop. |

Pictures: `jpg`, `jpeg`, `png`, `bmp`, `webp`, `tif`, `tiff`. Videos: `mp4`, `webm`, `mkv`, `mov`, `m4v`, `wmv`.

## 🪶 Light on your PC

- Written in **Rust**, talking to Windows directly.
- Hardware video decoding. Falls back to the CPU (WARP) when there is no GPU.
- Paused wallpapers stop video playback and rendering.

## 🎛️ The controls

**Tray icon** (in hidden icons):

- **Right-click:** Pause/Resume, Mute, Volume, Next wallpaper, Playback rules, Quality, Settings, Quit.
- **Left-click:** Settings.

**Settings has four sections:**

| Page | What is in it |
|---|---|
| Playback | Your pictures and videos per screen, folders, sort, search, multi-select. Right-click to rename, move, show in Explorer or remove (to the Recycle Bin). |
| Steam Workshop | Wallpaper Engine items downloaded through Steam: import a video, or see why the rest are unsupported. |
| Settings | Fit, position, zoom, colour or blurred background, sound per screen, the playback rules, quality and Start with Windows. |
| About | Version, license and credits. |

Settings live in `%APPDATA%\NJ-Wallpaper\config.toml` (the original compatibility path). The app picks up edits within half a second.

## 👤 Credits and attribution

- **Original project:** [NJ-Wallpaper](https://github.com/NJ-Burrito/NJ-Wallpaper) by [Nader Alzghoul (NJ-Burrito)](https://github.com/NJ-Burrito). LAVENDEL is an independent derivative; the original author did not make these changes and does not endorse LAVENDEL.
- **License:** MIT. The original copyright notice is preserved in [LICENSE](LICENSE). LAVENDEL's changes are provided under the same MIT terms.
- Wallpapers belong to their authors.

<details>
<summary><b>🔧 Build and test</b></summary>

```
cargo build --release                              # target\release\LAVENDEL.exe
cargo test                                         # unit tests
```

</details>

<details>
<summary><b>⚙️ How it is built</b></summary>

- **Rust**, with the `windows` crate for Win32 and COM.
- **Desktop layer:** a child window inside the desktop's WorkerW; it re-attaches when Explorer restarts.
- **Graphics:** one Direct3D 11 device for all screens: the GPU when there is one, WARP when not.
- **Video:** hardware decoding through Media Foundation's Media Engine; the Source Reader without a GPU.
- **Stills:** decoded by WIC.
- **Settings:** a WebView2 page in its own short-lived process (`LAVENDEL.exe /settings`).
- **Updates:** none in the app. It never checks GitHub or installs anything; build a newer LAVENDEL copy when you want one.

</details>

---

# LAVENDEL

Живые обои для Windows из ваших картинок и видео. Бесплатно, с открытым исходным кодом (MIT).

> **LAVENDEL — независимая производная [NJ-Wallpaper](https://github.com/NJ-Burrito/NJ-Wallpaper), оригинального проекта [Nader Alzghoul (NJ-Burrito)](https://github.com/NJ-Burrito).** Это не оригинальный проект; его автор не вносил этих изменений и не поддерживает LAVENDEL.

## ⚡ Установка

Скачайте последнюю сборку `LAVENDEL.exe` на [GitHub Releases](https://github.com/VoxSilentii/LAVENDEL/releases/latest) и запустите её. Приложение установится само. Сборка из исходников описана ниже.

Для сборки нужны Rust и Visual Studio Build Tools с рабочей нагрузкой C++ (MSVC) и Windows SDK. Для запуска — 64-битная Windows и WebView2 Runtime для окна настроек (обычно уже установлен).

```powershell
cargo build --release
.\target\release\LAVENDEL.exe
```

Имена пакета, папки установки и путей к данным намеренно совпадают с NJ-Wallpaper, чтобы существующие установки оставались совместимыми. Видимое пользователю имя и исполняемый файл — LAVENDEL.

- Устанавливается в `%LOCALAPPDATA%\NJ-Wallpaper` и запускается.
- Новая копия, запущенная так же, заменяет установленную.
- Удаление: `LAVENDEL.exe /uninstall` останавливает приложение и убирает автозапуск; файлы остаются в `%LOCALAPPDATA%\NJ-Wallpaper`.

### Замена существующей установки NJ-Wallpaper

Остановите приложение, положите `LAVENDEL.exe` в `%LOCALAPPDATA%\NJ-Wallpaper` и запустите снова. Существующие `%APPDATA%\NJ-Wallpaper\config.toml` и библиотека обоев не затрагиваются.

## ✨ Что делает

| | |
|---|---|
| 🎬 **Обои** | Ваше видео (со звуком, если нужно) или картинка за иконками рабочего стола. |
| 🖥️ **Каждый экран** | Свой файл, режим (Fill, Fit, Stretch, Center, Tile, Span), масштаб, фон и звук. |
| 🧩 **Steam Workshop** | Элементы Wallpaper Engine, уже скачанные через Steam (нужны Steam и Wallpaper Engine). Видео можно импортировать в библиотеку; сцены, web- и application-элементы помечаются как неподдерживаемые. |
| ⏸️ **Правила воспроизведения** | Когда другое приложение играет звук, активно, развёрнуто или на весь экран, при работе от батареи, в режиме экономии, при заблокированном или удалённом сеансе: продолжать, выключать звук, ставить на паузу или останавливать. |

Картинки: `jpg`, `jpeg`, `png`, `bmp`, `webp`, `tif`, `tiff`. Видео: `mp4`, `webm`, `mkv`, `mov`, `m4v`, `wmv`.

## 🪶 Лёгкость

- Написано на **Rust**, напрямую работает с Windows.
- Аппаратное декодирование видео. Без GPU — программный путь (WARP).
- Обои на паузе останавливают воспроизведение видео и отрисовку.

## 🎛️ Управление

**Значок в трее** (в скрытых значках):

- **ПКМ:** пауза/продолжить, звук, громкость, следующий файл, правила, качество, настройки, выход.
- **ЛКМ:** настройки.

**В настройках четыре раздела:**

| Раздел | Что внутри |
|---|---|
| Playback | Картинки и видео по экранам, папки, сортировка, поиск, множественный выбор. ПКМ — переименовать, переместить, показать в Проводнике или удалить (в Корзину). |
| Steam Workshop | Элементы Wallpaper Engine, скачанные через Steam: импорт видео или причина, по которой остальные не поддерживаются. |
| Settings | Режим, положение, масштаб, цветной или размытый фон, звук по экранам, правила воспроизведения, качество и Start with Windows. |
| About | Версия, лицензия и авторы. |

Настройки хранятся в `%APPDATA%\NJ-Wallpaper\config.toml` (прежний путь для совместимости). Изменения файла подхватываются менее чем за полсекунды.

## 👤 Авторы и атрибуция

- **Оригинальный проект:** [NJ-Wallpaper](https://github.com/NJ-Burrito/NJ-Wallpaper) от [Nader Alzghoul (NJ-Burrito)](https://github.com/NJ-Burrito). LAVENDEL — независимая производная; оригинальный автор этих изменений не делал и LAVENDEL не поддерживает.
- **Лицензия:** MIT. Уведомление об авторских правах сохранено в [LICENSE](LICENSE). Изменения LAVENDEL распространяются на тех же условиях MIT.
- Обои принадлежат их авторам.

<details>
<summary><b>🔧 Сборка и тесты</b></summary>

```
cargo build --release                              # target\release\LAVENDEL.exe
cargo test                                         # модульные тесты
```

</details>

<details>
<summary><b>⚙️ Как это устроено</b></summary>

- **Rust**, крейт `windows` для Win32 и COM.
- **Слой рабочего стола:** дочернее окно внутри WorkerW; переподключается при перезапуске Explorer.
- **Графика:** одно устройство Direct3D 11 на все экраны: GPU, если он есть, иначе WARP.
- **Видео:** аппаратное декодирование через Media Engine в Media Foundation; без GPU — Source Reader.
- **Картинки:** декодирование через WIC.
- **Настройки:** страница WebView2 в отдельном недолговечном процессе (`LAVENDEL.exe /settings`).
- **Обновления:** встроенного обновления нет. Приложение не обращается к GitHub и ничего не устанавливает; новая версия — это новая сборка LAVENDEL.

</details>
