# Hyperemia

Daemon de wallpaper estilo Noctalia (V1): una superficie layer-shell por
salida (`loon:blood-wallpaper`), imagen con cover centrado y transiciones
shader entre dos texturas.

Separacion deliberada:

- **Blood** (`blood/hyperemia/`): estado explicito del daemon, seleccion de
  imagen/efecto, progreso/easing, parametros y matematica hexagonal.
  Se compila como cdylib C ABI (`@export`) y Rust lo enlaza via FFI.
- **Rust** (`src/modules/`): solo lo que Blood no ofrece — superficie
  Wayland layer-shell, render wgpu, decode png/jpeg/webp e IPC por socket
  Unix.

## Uso

```sh
hyperemia --image ~/Pictures/wall.png --effect honeycomb --duration-ms 1800  # daemon (foreground)
hyperemia set ~/Pictures/otra.jpg fade     # IPC (mismo binario, modo cliente)
hyperemia set ~/Pictures/x.png random      # efecto aleatorio entre los 7
hyperemia next | prev                      # en la playlist del directorio actual
hyperemia list-effects                     # fade wipe disc grow stripes wave honeycomb random
hyperemia pause lock                       # pausa por motivo (acumulable)
hyperemia resume lock
hyperemia duration 1500
hyperemia status
```

Efectos: `fade`, `wipe`, `disc`, `grow`, `stripes`, `wave`, `honeycomb`
(insignia: revelado por anillos hexagonales desde el centro).

## Build

```sh
nix build          # packages.default = hyperemia
cargo build        # requiere el compilador blood en PATH (o BLOOD_BIN)
cd blood && blood test
```

El binario enlaza `libhyperemia_blood.so`: en el paquete Nix va en
`$out/lib` junto al binario con rpath patcheado.

## Estado V1

Ver `odd/tasks/wallpaper-daemon.md` (specs S1-S8, tareas y verificacion).
