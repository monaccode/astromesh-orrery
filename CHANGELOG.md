# Changelog

## [Unreleased]

### Added

- Servidor MCP local (`orrery::mcp`): streamable HTTP en `http://127.0.0.1:<puerto efímero>/mcp`
  sobre `rmcp` + axum, en su propio hilo con runtime tokio; token bearer aleatorio de 32 bytes por
  arranque (comparación en tiempo constante, 401 antes de cualquier manejo MCP); se detiene al
  soltar `McpServer`. Tools de workspace `read_file`, `write_file`, `edit_file`, `list_files`
  (respeta `.gitignore`), `grep` y `run_command` (`cmd /c` / `sh -c`, timeout que mata el árbol de
  procesos, timeout máximo de 10 min, salida limitada a 64 KiB), confinadas a la raíz del proyecto
  tras resolver `..`, symlinks y junctions; una ruta absoluta fuera de la raíz (UNC, dispositivo,
  otra unidad) se rechaza sin tocar el disco ni la red. `read_file` lee por streaming hasta 256 KiB
  y `grep` va línea a línea y omite (y nombra) archivos de más de 4 MiB. Los errores vuelven como
  resultados `isError`. `tool_catalog()` es la
  fuente única de la lista de tools y marca las de escritura.
- Tools de paneles por MCP (`orrery::mcp::panes`): `list_panes` (`[{id, kind, label, state}]`),
  `read_pane` (últimas N líneas de la pantalla visible, 60 por defecto), `send_to_pane` (texto
  tecleado, cada salto de línea es Enter; error si el panel no existe o ya salió), `spawn_pane`
  (claude, codex o shell al final de la pestaña activa, sin mover el foco del usuario; los paneles
  de agente todavía no están disponibles) y `wait_pane` (`regex`, `idle_ms`, `exit` o `waiting`;
  devuelve `{matched, timed_out, state}`, timeout de 120 s por defecto y 10 min como máximo).
  `send_to_pane` y `spawn_pane` son de escritura. `McpServer::start(root, panes)` las lista y sirve
  solo con un `PaneBridge`; el loop las contesta en cada tick sin bloquearse: las esperas quedan
  pendientes y se re-chequean hasta que coinciden, el panel sale o se cierra, o vence el timeout.
  Cada llamada tiene plazo (5 s, o el timeout de la espera + 2 s) y si el loop no contesta vuelve
  "Orrery did not answer in time"; las regex de `wait_pane` compilan con un tope de 1 MiB.

## [0.0.1] - 2026-11-27

### Added

- Diseño de Orrery (`docs/design.es.md`): multiplexor de consola en Rust con paneles de CLIs
  oficiales (suscripción) y paneles de agentes Astromesh, supervisor, servidor MCP de workspace y
  paneles, fases v0 (multiplexor), v1 (Astromesh adentro) y v2 (headless para pods).
- Logo, wordmark e ícono (`assets/`).
- Esqueleto del crate `orrery` (binario con `--version` y `-C <dir>`) y CI en Windows, macOS y Linux.
- Sesiones por proyecto (`.orrery/session.toml`), presets de paneles (claude, codex, shell, command) y resolución de comandos con shims `.cmd`/`.ps1` en Windows.
- Paneles PTY (`portable-pty`, ConPTY en Windows) con pantalla emulada `vt100` (2000 líneas de scrollback), escritura, redimensionado, kill y eventos `Output`/`Exited`; responde a las consultas de posición del cursor de ConPTY.
- Piezas puras: reparto de paneles (`layout`), codificación de teclas a bytes de PTY (`keys`) y detección de "te necesita" por actividad (`detect`).
- Estado de la app (`app`): pestañas, foco y tecla líder (`ctrl+space` por defecto) con comandos `n`/`x`/`t`/`s`/`q`, navegación de foco y pestañas, y `w` para saltar al panel que te necesita.
- Dibujo (`ui`): barra de pestañas con `◆` en las que te necesitan, paneles con borde ámbar en el foco y título `etiqueta · estado`, copia de la pantalla `vt100` (colores, negrita, cursiva, subrayado, inverso, caracteres anchos) y barra de estado con tecla líder, modos y `N waiting`.
- Loop principal (`orrery`): restaura la sesión del proyecto relanzando cada panel en su cwd (un panel que no arranca muestra el error y la app sigue), redibuja al menos cada 250 ms, redimensiona los paneles con la terminal, `n`/`t` abren paneles y pestañas en el directorio del proyecto, `s`/`q` guardan la sesión, y la terminal se restaura en toda salida, pánico incluido. Test end-to-end del binario dentro de un PTY.

- Documentación de uso (`docs/usage.md`): instalación desde el código, teclas, `session.toml` y la regla de "te necesita"; READMEs con estado v0 y sección de uso. Metadatos de `Cargo.toml` y macOS en la matriz de CI.

### Fixed

- El líder `ctrl+space` se reconoce también como Ctrl+Shift+2, Ctrl+@ o `Null`: así reporta el byte NUL
  ConPTY cuando Orrery corre dentro de otra terminal, y antes el líder no respondía.

- `w` desde una pestaña vacía ya alcanza el panel "te necesita" que está primero en el orden.
- Teclas: Ctrl+`@`..`_` (p. ej. Ctrl+`[`, Ctrl+`\`) y Alt+cualquier tecla (Backspace, Enter, flechas) se codifican completas; test que fija que un panel sin respuesta tras tu entrada sigue "Running".
- Windows: AltGr (que crossterm reporta como Ctrl+Alt) escribe su carácter (`@`, `€`, `\`…) en vez de mandar un byte de control.
- Paneles: la posición del cursor (`CSI 6 n`) se responde con la posición del momento del pedido, también cuando el pedido llega partido entre dos lecturas; y se responde el DA primario (`CSI c`), lo que quita la espera de 2 s de la consulta de teclado de crossterm en unix.
- Pegar: lo tecleado para un panel en una misma tanda de entrada sale en una sola escritura, y si son varias teclas con Enter y el panel pidió bracketed paste se envía como pegado (`ESC [200~ … ESC [201~`), así un CLI no envía el mensaje en el primer salto de línea.
- Dibujo: el atributo tenue (`SGR 2`) de la pantalla del panel se copia (`Modifier::DIM`).
- Sesiones: un `session.toml` con `tabs = []` arranca con la pestaña por defecto y conserva el resto de la configuración, en vez de abrir una app sin paneles.
