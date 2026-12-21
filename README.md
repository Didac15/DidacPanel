# DidacPanel

Aplicación de escritorio nativa en Rust para **Windows 10/11 (x64)** —con arquitectura preparada para **Linux (PipeWire + Wayland/X11)**— que combina un **panel de sonidos (Soundboard)**, **cancelación de eco acústico real (WebRTC AEC3)** para jugar y hablar por Discord con altavoces sin eco, **supresión de ruido neuronal (RNNoise)** y un **Instant Replay de 30 segundos** con editor de recorte visual.

---

## Características principales

- **Cancelación de eco acústico real (WebRTC AEC3)**: utiliza la referencia del audio del sistema (WASAPI Loopback) para eliminar el eco de tus altavoces que entra por el micrófono físico en tiempo real (`ERLE > 48 dB` medido en pruebas sintéticas, `< 0.5 ms` por frame de 10 ms en modo release).
- **Supresión de ruido neuronal (RNNoise / `nnnoiseless`)**: reduce ruido estacionario (ventiladores, teclado, estática) manteniendo la claridad de la voz.
- **Puerta de ruido (Noise Gate), Ganancia y Limitador anticlipping**: ganancia de entrada/salida suavizada y limitador brickwall garantizando salida estrictamente en `[-1.0, 1.0]` sin `NaN`/`Inf`.
- **Soundboard Post-AEC lock-free**: reproduce clips locales (`MP3`, `WAV`, `OGG`, `FLAC`) decodificados a 48 kHz mono con **normalización automática de sonoridad (ITU-R BS.1770-4 K-weighted LUFS a -16 LUFS con techo anti-clipping 0.95)**. Los clips se mezclan **después de AEC3**, por lo que nunca son cancelados aunque también los escuches por tus altavoces (Monitor Local).
- **Instant Replay de 30 segundos (doble pista)**: captura continuamente en un búfer circular los últimos 30 segundos del audio de altavoces (loopback) y del micrófono ya procesado (o mezcla de ambos), permite congelar una instantánea sin detener la grabación, recortar visualmente sobre la forma de onda, preescuchar y **guardar directamente al Soundboard en 1 clic**.
- **Prueba de calibración A/B de 5 segundos**: graba 5 segundos simultáneos de micrófono crudo (*Raw*) y procesado (*Clean*) y permite compararlos localmente en tus altavoces/auriculares sin transmitir a Discord.
- **Ligero y nativo (< 60 MB RAM)**: interfaz gráfica inmediata en `egui`/`eframe` (`glow`), minimizado a la bandeja del sistema (*System Tray*) con consumo casi nulo en segundo plano y **atajos globales** funcionales incluso sobre juegos en pantalla completa.
- **100 % local y multiplataforma por diseño**: sin telemetría ni red; el 85–90 % del código (`dsp-core`, `library`, `app-ui`) es agnóstico al sistema operativo.

---

## Requisitos del sistema (Windows 10/11 x64)

1. **Rust toolchain** (Edition 2024; probado con `rustc 1.100.1` en `x86_64-pc-windows-gnu` o `x86_64-pc-windows-msvc`).
2. **VB-Audio Virtual Cable** (gratuito) para exponer el micrófono virtual a Discord, OBS, Zoom o juegos:
   - Descarga oficial: <https://vb-audio.com/Cable/>

---

## Compilación y ejecución

> **Nota sobre PATH en PowerShell**: si `cargo` no está en el `PATH` de la sesión actual, antepone `$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"`.

### Compilar en modo Release (recomendado para baja latencia y mínimo CPU)

```powershell
cargo build --workspace --release
```

El ejecutable queda en:

```powershell
.\target\release\DidacPanel.exe
```

### Modos de diagnóstico por CLI

Antes de abrir la interfaz gráfica (o para depurar dispositivos de audio y rendimiento DSP):

```powershell
# Listar micrófonos físicos, altavoces/salidas, frecuencias de muestreo y estado de VB-Cable
.\target\release\DidacPanel.exe --list-devices

# Ejecutar autocomprobación headless (enumeración de dispositivos, pipeline DSP completo y librería)
.\target\release\DidacPanel.exe --self-test
```

### Ejecutar tests automatizados y benchmark de rendimiento Release

```powershell
# Suite completa en modo debug
cargo test --workspace

# Suite completa en modo release (incluye benchmark DSP < 2.5 ms/frame sobre >= 10 s de audio)
cargo test --workspace --release -- --nocapture

# Comprobación de formato y lints estrictos
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

---

## Guía paso a paso: Configurar VB-Cable

Para enviar tu micrófono limpio + los sonidos del Soundboard a Discord sin que Discord escuche el micrófono físico sin procesar, necesitas un cable de audio virtual:

1. **Instala VB-Audio Virtual Cable**:
   - Descarga el instalador desde <https://vb-audio.com/Cable/>.
   - Extrae el archivo `.zip`, haz clic derecho en `VBCABLE_Setup_x64.exe` y selecciona **Ejecutar como administrador**.
   - Haz clic en **Install Driver** y **reinicia Windows** al finalizar.
2. **Comprueba la frecuencia de muestreo en Windows (recomendado 48000 Hz)**:
   - Abre *Configuración de sonido* -> *Más opciones de configuración de sonido* (`mmsys.cpl`).
   - En la pestaña **Reproducción**, abre las propiedades de **`CABLE Input (VB-Audio Virtual Cable)`** -> pestaña *Opciones avanzadas* -> selecciona **24 bits, 48000 Hz** (o 16 bits, 48000 Hz).
   - En la pestaña **Grabación**, abre las propiedades de **`CABLE Output (VB-Audio Virtual Cable)`** -> *Opciones avanzadas* -> selecciona **48000 Hz**.
   - **Importante**: NO establezcas `CABLE Input` como dispositivo de reproducción predeterminado de Windows (tus altavoces o auriculares físicos deben seguir siendo la salida predeterminada).
3. **Configura los dispositivos en DidacPanel (pestaña *Audio & AEC*)**:
   - **Micrófono físico (Capture)**: selecciona tu micrófono real (p. ej. USB / XLR).
   - **Altavoces de referencia (Loopback)**: selecciona tus altavoces físicos (el mismo dispositivo por donde sale Discord y el audio de tus juegos).
   - **Salida Micrófono Virtual**: DidacPanel detecta y selecciona automáticamente **`CABLE Input (VB-Audio Virtual Cable)`**.
   - **Monitor local (opcional)**: activa el monitor si quieres oír los clips del Soundboard o la preescucha de Instant Replay / Test A/B por tus altavoces/auriculares. Si usas altavoces físicos, AEC3 cancelará automáticamente el retorno del monitor para que no vuelva con eco.

---

## Configuración exacta recomendada en Discord

Para obtener la mejor calidad de voz y evitar que Discord distorsione o silencie los efectos del Soundboard:

1. Abre **Discord** -> **Ajustes de usuario** -> **Voz y vídeo**.
2. **Dispositivo de entrada (Input Device)**: selecciona **`CABLE Output (VB-Audio Virtual Cable)`**.
3. **Dispositivo de salida (Output Device)**: selecciona tus **altavoces físicos** (deben coincidir con el dispositivo *Loopback* seleccionado en DidacPanel).
4. **Desactiva el procesado redundante de Discord** (ya lo realiza DidacPanel antes de mezclar los clips):
   - **Cancelación de eco (Echo Cancellation)**: **DESACTIVADO** (evita doble cancelación y artefactos metálicos).
   - **Supresión de ruido (Krisp / Estándar)**: **NINGUNO / DESACTIVADO** *(crítico: Krisp está entrenado para eliminar sonidos que no sean voz humana y cortaría tus efectos del Soundboard)*.
   - **Control automático de ganancia (Automatic Gain Control)**: **DESACTIVADO** (DidacPanel ya normaliza los clips a -16 LUFS y controla el pico con el limitador).
5. **Sensibilidad de entrada**:
   - Desactiva *"Determinar automáticamente la sensibilidad de entrada"*.
   - Sitúa el deslizador en un valor bajo (aprox. **`-70 dB` a `-60 dB`**) para que tanto tu voz suave como los clips del Soundboard pasen sin cortes, apoyándote en el **Noise Gate** y **RNNoise** de DidacPanel para mantener silencio cuando no hablas.

---

## Uso rápido: Calibración A/B de 5 segundos e Instant Replay (30 s)

### Prueba de calibración A/B (5 s)

1. Ve a la pestaña **Audio & AEC**.
2. Pon algo de audio en tus altavoces (un vídeo o música) y pulsa **Record 5s A/B Test**.
3. Habla normalmente durante 5 segundos mientras suena el audio de fondo.
4. Al terminar, alterna entre **Play Raw** (micrófono crudo) y **Play Clean** (tras AEC3 + RNNoise + Gate) para verificar localmente la cancelación de eco y ajustar la intensidad de AEC3 (`Low` / `Medium` / `High`) o el umbral del *Noise Gate* sin enviar audio a Discord.

### Instant Replay de 30 segundos

1. Mientras juegas o hablas, DidacPanel mantiene en memoria los últimos 30 segundos de audio en dos pistas separadas (Altavoces + Micrófono limpio) sin impacto en el hilo de audio.
2. Pulsa tu atajo global de **Instant Replay** (o el botón **Capture Last 30s** en la pestaña *Instant Replay*).
3. Elige la pista que quieres conservar: **Altavoces**, **Micrófono** o **Mezcla**.
4. Arrastra los tiradores de **Inicio** y **Fin** sobre la forma de onda y pulsa **Preview Trim** para comprobar el corte.
5. Pulsa **Save to Soundboard**: el recorte se exporta como WAV a 48 kHz, se analiza su sonoridad y aparece al instante listo para reproducirse en el Soundboard.

---

## Ubicación de configuración y librería

DidacPanel nunca utiliza rutas fijas de Windows; resuelve las carpetas estándar del sistema mediante `directories::ProjectDirs::from("com", "DidacPanel", "DidacPanel")`:

- **Windows**: `%APPDATA%\DidacPanel\DidacPanel\`
  - `config\config.toml`: dispositivos seleccionados, parámetros DSP, atajos globales y preferencias.
  - `data\library.json`: catálogo de clips (nombre, categoría, etiquetas, volumen, ganancia de normalización, picos de forma de onda, atajo).
  - `data\clips\`: copias locales gestionadas con nombres libres de colisiones.
- **Linux (futuro)**: `~/.config/didacpanel/` y `~/.local/share/didacpanel/`.

Todos los guardados usan escritura atómica (*archivo temporal hermano + `sync_all` + `rename`*) para evitar archivos corruptos ante cortes de luz o cierres inesperados.

---

## Arquitectura técnica

Consulta [ARCHITECTURE.md](ARCHITECTURE.md) para el diagrama completo del flujo de audio en tiempo real, las reglas estrictas de *RT-Safety* y la guía de implementación para portar la capa `platform` a **Linux (PipeWire + Wayland XDG GlobalShortcuts)**.
