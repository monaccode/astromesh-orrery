<p align="center">
  <img src="https://raw.githubusercontent.com/monaccode/astromesh-orrery/main/assets/logo.png" alt="Astromesh Orrery" width="640">
</p>

# astromesh-orrery

**Una sola consola para todos tus agentes de código, con Astromesh en el centro.**

*[Read in English](https://github.com/monaccode/astromesh-orrery/blob/main/README.md)*

> **Estado: v1 en progreso: multiplexor y paneles de agentes Astromesh, se compila desde el código.**
> El diseño está en [docs/design.es.md](docs/design.es.md); todavía no hay release publicada. El
> checklist de aceptación de la v1 está en [docs/v1-acceptance.md](docs/v1-acceptance.md) (en inglés).

Un orrery es la maqueta mecánica del sistema solar: muchos cuerpos moviéndose a la vez, todos
engranados al mismo centro. Orrery es un multiplexor de terminal para agentes de código, al estilo
herdr, escrito en Rust, donde el centro es el runtime de agentes de
[Astromesh](https://github.com/monaccode/astromesh).

## Dos tipos de panel

- **Paneles de CLI:** `claude`, `codex`, `pi`, una shell o cualquier comando, en una terminal real.
  Cada CLI usa su propio login, o sea la suscripción que ya pagás. Orrery solo lee la pantalla y
  escribe teclas; nunca toca las credenciales de la CLI.
- **Paneles de Astromesh:** un agente nativo (YAML `astromesh/v1`) que corre en `astromeshd`, con
  los providers del core: API keys para modelos frontier o modelos locales.

Un **supervisor** (agente Astromesh) abre paneles, les manda trabajo, lee lo que imprimen y los
espera: una tarea se puede repartir como "Claude implementa, un agente nativo revisa".

## Uso

```
cargo install --git https://github.com/monaccode/astromesh-orrery --branch develop
orrery            # o: orrery -C <directorio del proyecto>
```

Las teclas, `session.toml`, los paneles de agentes y la regla de "te necesita" están en [docs/usage.md](docs/usage.md)
(en inglés).

Los agentes nativos necesitan una clave de proveedor o un modelo local; hasta que se publique el core
0.76.0, apuntá `[astromesh] core` a un checkout local del core.

## Fases

| Fase | Qué trae |
|---|---|
| **v0: multiplexor** | Paneles PTY (claude, codex, shell), layout, sesiones por proyecto, detección de "te necesita". Windows 11, macOS y Linux. |
| **v1: Astromesh adentro** | Link con astromeshd, paneles de agente nativo, tools MCP de workspace y paneles, compuerta de confirmación para tools MCP (cambio chico en el core), supervisor. |
| **v2: headless** | `orrery run --headless` para CI y pods chicos (Agents as a Service), imagen de contenedor. En pods solo API keys o modelos locales. |

## Qué no va a hacer

- Usar el token de una suscripción de Claude o ChatGPT desde su código: las suscripciones solo se
  usan corriendo la CLI oficial.
- Reescribir el loop de agentes en Rust: routing, memoria, guardrails y traces siguen en el core.
- Ser un editor o un IDE.

## Licencia

Apache-2.0. Parte del [ecosistema Astromesh](https://monaccode.github.io/astromesh/#ecosystem).
