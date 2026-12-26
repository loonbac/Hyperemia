# Hyperemia wallpaper daemon (Blood + Rust minimal)

Daemon de wallpaper estilo Noctalia. Rust solo para lo que Blood aun no ofrece; Blood para estado, seleccion, progreso/easing, parametros y matematica hexagonal. Binario real desde el dia uno, sin prototipo dentro de PORT.

## Specs
S1: "construir un daemon de wallpaper estilo Noctalia en Blood + Rust minimo. Binario real desde el dia uno, sin prototipo dentro de PORT."
S2: "Rust solo para lo minimo que Blood aun no ofrece: superficie Wayland layer-shell (namespace loon:blood-wallpaper), render wgpu, decode png/jpeg/webp a textura, IPC socket Unix."
S3: "Blood: estado del daemon, seleccion imagen/efecto, progreso/easing, parametros y matematica hexagonal."
S4: "Referencia de runtime Blood: ~/Proyectos/port/blood (workspace) — reutilizar como dependencia/ruta o vendorizar lo minimo, a tu criterio; no copies la terminal entera."
S5: "V1: una superficie por salida, cover centrado; IPC set <img> [efecto], next/prev, list-effects, status (foreground como servicio de sesion)"
S6: "transiciones shader crossfade entre dos texturas: fade, wipe, disc, grow, stripes, wave y honeycomb (insignia), opcion random, duracion configurable ~1.5-2s; idle sin loop de render; pausa/reanudar por motivos por IPC si cuesta poco (si no, pendiente documentado)"
S7: "flake propio con paquete del daemon (packages.default = el daemon), metadatos listos para consumirlo como input desde .nixos."
S8: "tests Blood de la matematica de transiciones (hex/progreso); build + paquete Nix; prueba visual en niri real (captura mitad de honeycomb y estatico, cerrar solo instancias propias por exe). No tocar la ventana/config de PORT del usuario (repo de referencia, solo lectura)."

## Tasks
T1 S1-S8 explore Blood reuse in this machine (port layout, runtime, tests) commit:-
T2 S1-S4 scaffold repo Odd+mods Cargo/Blood workspace commit:-
T3 S2,S5-S6 Rust host: layer-shell per output, wgpu shaders effects, decode, IPC set/next/prev/list-effects/status/pause commit:-
T4 S3,S6 Blood: state, selection, easing/progress, hex math, params commit:-
T5 S7 flake packages.default daemon commit:-
T6 S8 tests Blood+rust, build, visual niri check or documented not-verified on VPS commit:-

## Log
L1 (verbatim order from session 01a2a613..., relayed in exported session 01a2aedb..., entries [6]): "Orden de trabajo (repo Hyperemia, sesion encargada): construir un daemon de wallpaper estilo Noctalia en Blood + Rust minimo. Binario real desde el dia uno, sin prototipo dentro de PORT.\n\nArquitectura: Rust solo para lo minimo que Blood aun no ofrece: superficie Wayland layer-shell (namespace loon:blood-wallpaper), render wgpu, decode png/jpeg/webp a textura, IPC socket Unix. Blood: estado del daemon, seleccion imagen/efecto, progreso/easing, parametros y matematica hexagonal. Referencia de runtime Blood: ~/Proyectos/port/blood (workspace) — reutilizar como dependencia/ruta o vendorizar lo minimo, a tu criterio; no copies la terminal entera.\n\nV1: una superficie por salida, cover centrado; IPC set <img> [efecto], next/prev, list-effects, status (foreground como servicio de sesion); transiciones shader crossfade entre dos texturas: fade, wipe, disc, grow, stripes, wave y honeycomb (insignia), opcion random, duracion configurable ~1.5-2s; idle sin loop de render; pausa/reanudar por motivos por IPC si cuesta poco (si no, pendiente documentado); flake propio con paquete del daemon (packages.default = el daemon), metadatos listos para consumirlo como input desde .nixos.\n\nVerificacion: ODD propio en Hyperemia (odd/tasks/<feature>.md + espejo Engram) antes de escribir; tests Blood de la matematica de transiciones (hex/progreso); build + paquete Nix; prueba visual en niri real (captura mitad de honeycomb y estatico, cerrar solo instancias propias por exe). No tocar la ventana/config de PORT del usuario (repo de referencia, solo lectura).\n\nAl cerrar responde a esta sesion (01a2a613-11d0-70c0-adb0-708d4a0e4eda): commits exactos, atributo Nix y path del binario, separacion Rust/Blood lograda, verificado/no verificado, trampas. La integracion en .nixos (input, servicio de sesion, layer-rule, reemplazar awww en niri-backdrop) la hago yo con el paquete listo."
L2 usuario (sesion nueva, esta maquina): "primero traete el md de plantilla de modular de mi home" — ya cumplido en sesion anterior (AGENTS.md 293 lineas, diff vacio); verificado en esta maquina: existe AGENTS.md sin trackear.
L3 usuario (sesion nueva): "inicializa el repo, quiero que leas el archivo pi-session-2026-12-25T20-19-17-682Z_...html que tienes aqui para continuar lo que la sesion anterior intento hacer, como tu eres una nueva maquina entonces tendras que retomar el trabajo pero no tienes nada basicamente"
L4 evidencia esta maquina (vps-hostbrr): git sin commits; solo AGENTS.md + HTML sin trackear; ~/Proyectos/port existe pero NO ~/Proyectos/port/blood ni ~/.local/blood; cargo presente, nix/niri/blood no en PATH. La referencia Blood de la orden no esta tal cual en esta maquina: depende del mapa del explorador (T1) si PORT contiene runtime Blood utilizable o hay que vendorizar minimo / declarar no-verificado.
L5 evidencia: Blood SI existe en nixos-pc (~/Proyectos/port/blood workspace + ~/.local/blood binario 0.0.22); en esta VPS no existia. Instalado blood 0.0.23 desde anomalyco/blood release en ~/.blood (internet disponible).
L6 decision reversible: Blood como cdylib C ABI (@export + blood build --emit cdylib --emit-header) enlazado desde Rust via FFI; Rust = layer-shell+wgpu+decode+IPC. Rechazado: duplicar matematica en Rust (rompe separacion S3) y subproceso Blood por frame (estado duplicado). Riesgo: flake necesita el compilador blood (fetchurl release) — T5.
