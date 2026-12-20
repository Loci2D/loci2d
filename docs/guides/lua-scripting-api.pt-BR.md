# Referência da API de Scripting Lua do Servidor Loci2D

> 🌐 *Read in [English](lua-scripting-api.md)*
>
> 🚀 *Primeira vez com Loci2D? Comece pelo [Tutorial de Início Rápido em 15 Minutos](quickstart.pt-BR.md).*

As regras autoritativas de jogo no `loci2d` rodam dentro de uma **VM Lua 5.4 sandboxed e determinística** (`mlua`) embutida em cada `Instance`. Os scripts nunca alteram o estado Rust diretamente; em vez disso, leem snapshots canônicos via `Loci.*` e enfileiram mutações adiadas via `Loci.Commands.*`.

---

## 1. Modelo de Execução, Sandbox e Determinismo

- **Padrão CommandBuffer ([ADR-0014](../adr/pt/0014-scripting-embutido-lua-e-command-buffer.md)):** Toda chamada `Loci.Commands.*` enfileira um comando no `CommandBuffer` do callback atual. Os comandos são aplicados sequencialmente em fronteiras determinísticas após o retorno do callback Lua.
- **Bibliotecas Padrão Sandboxed:** Apenas `table`, `string` e `math` são carregadas. `io`, `os`, `package` (sistema de arquivos do host) e `debug` são excluídas.
- **Iteração Determinística (`dpairs`):** A função global `pairs` é desabilitada (`nil`) pois a ordem de hash em Lua não é determinística. Use `dpairs(tbl)` para iterar chaves em ordem determinística ordenada (`ipairs` continua disponível para arrays 1-indexados).
- **PRNG Determinístico:** `math.random([min, [max]])` é substituído por um PRNG LCG 64-bit determinístico inicializado por `--seed` (padrão `42`).
- **Limite de Instruções (Proteção DoS):** Cada execução de callback é limitada a `100.000` instruções Lua.
- **VFS Multi-Arquivo (`require`):** Quando `--scripts-dir` / `--map` aponta para um diretório com `main.lua`, todos os arquivos `.lua` desse diretório são empacotados em um Sistema de Arquivos Virtual JSON (até 256 arquivos / 10 MB) e embutidos nos replays `.loci`. Use `require("modules.combat")` para carregar `modules/combat.lua` (dependências circulares são rejeitadas).

---

## 2. Tipos Base e Logging

### `Loci.Vector2(x, y)`
Constrói um vetor 2D determinístico em ponto fixo (`I16F16`, intervalo `-32.768` a `+32.767,99998`).

Qualquer função da API que espere um vetor aceita **tanto** um userdata `Loci.Vector2` quanto uma tabela Lua simples `{ x = number, y = number }`.

| Método / Operador | Retorno | Descrição |
|---|---|---|
| `v:x_float()` | `number` | Componente X convertido para `f64` |
| `v:y_float()` | `number` | Componente Y convertido para `f64` |
| `v:distance_to(other)` | `number` | Distância euclidiana determinística até `other` (`Vector2`) |
| `v:length()` | `number` | Comprimento euclidiano determinístico |
| `v:normalize()` | `Vector2` | Vetor unitário normalizado (ou `(0, 0)` se comprimento zero) |
| `v1 + v2` / `v1 - v2` | `Vector2` | Soma / subtração vetorial em ponto fixo |

### `Loci.Log`
Logging estruturado do servidor integrado ao filtro `LOCI_LOG` / `--log-level` (subsistema `[Lua]`):
- `Loci.Log.info(msg)`
- `Loci.Log.warn(msg)`
- `Loci.Log.error(msg)`

---

## 3. Consultas de Leitura (`Loci.*`)

As funções de leitura consultam o estado canônico da `Instance` **antes** da aplicação dos comandos enfileirados no `CommandBuffer`.

### Entidades
| Função | Retorno | Descrição |
|---|---|---|
| `Loci.get_entity(id)` | `table \| nil` | Tabela completa da entidade (veja campos abaixo) |
| `Loci.get_entity_by_name(name)` | `number \| nil` | Primeiro ID de entidade correspondente a `name` |
| `Loci.get_entity_name(id)` | `string \| nil` | `name` / blueprint da entidade |
| `Loci.get_entity_type(id)` | `string \| nil` | `"Player"`, `"NPC"`, `"Prop"` ou `"Projectile"` |
| `Loci.get_entity_position(id)` | `Vector2 \| nil` | Posição atual no mundo (`Loci.Vector2`) |
| `Loci.get_velocity(id)` | `{ x = number, y = number } \| nil` | Vetor velocidade atual |
| `Loci.get_move_speed(id)` | `number \| nil` | `move_speed` de navegação (se possuir `NavigationComponent`) |
| `Loci.get_entity_radius(id)` | `number \| nil` | Raio do colisor circular (ou `nil` se não possuir colisor circular) |
| `Loci.get_entity_property(id, key)` | `string \| nil` | Valor da propriedade customizada (armazenadas como strings) |
| `Loci.get_entities_in_radius(pos, radius, [include_collider_radius])` | `number[]` | Lista de IDs dentro de `radius` a partir de `pos` (`radius >= 0`, finito). Quando `include_collider_radius == true`, considera a borda do colisor da entidade em vez de apenas o centro. |

**Campos da Tabela `Loci.get_entity(id)`:**
`id` (`number`), `name` (`string`), `blueprint` (`string`), `entity_type` (`"Player" | "NPC" | "Prop" | "Projectile"`), `position` (`Vector2`), `velocity` (`{ x, y }`), `is_sensor` (`boolean`), `radius` (`number`, presente se possuir colisor circular), `lifetime_ticks` (`number`, presente se TTL ativo), `properties` (`table<string, string>`).

### Globais e Obstáculos Estáticos
| Função | Retorno | Descrição |
|---|---|---|
| `Loci.get_global(key)` | `string \| nil` | Valor de propriedade global da partida |
| `Loci.get_obstacle(id)` | `table \| nil` | Snapshot completo do obstáculo (`id`, `blueprint`, `is_solid`, `collision_type`, `position`, `shape`, `width`/`height` para `"aabb"` ou `radius` para `"circle"`, `properties`) |
| `Loci.get_obstacle_position(id)` | `Vector2 \| nil` | Centro do obstáculo estático |
| `Loci.get_obstacle_property(id, key)` | `string \| nil` | Valor da propriedade customizada do obstáculo |
| `Loci.get_obstacles_by_blueprint(blueprint)` | `number[]` | Lista de IDs de obstáculos com o `blueprint` informado |

---

## 4. Comandos Autoritativos (`Loci.Commands.*`)

### Entidades e Projéteis
| Função | Retorno | Descrição |
|---|---|---|
| `Loci.Commands.spawn_entity(opts)` | `number` (`entity_id`) | Pré-aloca e retorna o novo `entity_id` imediatamente para encadear comandos no mesmo tick. Obrigatórios: `blueprint` (`string` não vazia), `position` (`Vector2` ou `{x, y}`). Opcionais: `entity_type` (`"Player" \| "NPC" \| "Enemy" \| "Prop" \| "Projectile"`, padrão `"Prop"`), `velocity`, `move_speed` (padrão `1.0`), `radius` (finito `> 0`, padrão `2.0`), `is_sensor` (padrão `true` para `"Projectile"`, `false` nos demais), `lifetime_ticks` (`> 0`), `collision_layer` (`u16`), `collision_mask` (`u16`), `properties` (`table` de string/number/boolean). |
| `Loci.Commands.destroy_entity(id)` | `nil` | Remove a entidade e limpa seu mapeamento de sessão, se aplicável |
| `Loci.Commands.set_position(id, pos)` | `nil` | Teleporta a entidade para `pos` (limitado a `MapBounds`) |
| `Loci.Commands.set_velocity(id, vel)` | `nil` | Define o vetor velocidade linear (`vel`) |
| `Loci.Commands.set_navigation_target(id, target)` | `nil` | Define o destino de navegação click-to-move |
| `Loci.Commands.set_move_speed(id, speed)` | `nil` | Atualiza `NavigationComponent.move_speed` |
| `Loci.Commands.set_collider_radius(id, radius)` | `nil` | Atualiza o raio de um colisor circular em runtime (`radius` finito, `> 0`, `<= 32767.99998`); ajusta aos limites `MapBounds` e replica nos snapshots `WorldState` |
| `Loci.Commands.set_property(id, key, value)` | `nil` | Define propriedade replicada em `entity.properties` (`value` em `string`) |
| `Loci.Commands.set_collision_filter(id, layer, mask)` | `nil` | Define máscaras de colisão 16-bit `layer` e `mask` |
| `Loci.Commands.set_sensor(id, is_sensor)` | `nil` | Alterna modo sensor sem empurrão físico (`boolean`) |
| `Loci.Commands.set_lifetime(id, ticks)` | `nil` | Define TTL restante em ticks (`> 0`), ou passe `nil` / `<= 0` para remover auto-despawn |

### Ciclo de Partida, Globais e Timers
| Função | Retorno | Descrição |
|---|---|---|
| `Loci.Commands.set_global(key, value)` | `nil` | Define propriedade global replicada da partida (`string`, `string`) |
| `Loci.Commands.send_event(event_name, data)` | `nil` | Emite um evento de engine |
| `Loci.Commands.start_match()` | `nil` | Muda `MatchState` para `Running` |
| `Loci.Commands.pause_match()` | `nil` | Muda `MatchState` para `Paused` |
| `Loci.Commands.end_match(winner_data)` | `nil` | Muda `MatchState` para `Ended` com `winner_data` (`string`) |
| `Loci.Commands.start_timer(timer_id, delay_ticks)` | `nil` | Inicia um timer determinístico em ticks (`delay_ticks > 0`); sobrescreve timer ativo com mesmo `timer_id` |

### Limites do Mapa e Obstáculos Estáticos
| Função | Retorno | Descrição |
|---|---|---|
| `Loci.Commands.spawn_static_obstacle(opts)` | `number` (`obstacle_id`) | Pré-aloca e retorna `obstacle_id`. **AABB:** `position` + `width` + `height` (ambos `> 0`), ou `min` + `max` (`min < max`). **Círculo:** `position` + `radius` (`> 0`, `shape = "circle"` ou inferido quando `radius` é passado sem `width`/`height`). Opcionais: `blueprint`, `collision_type` (`"solid" \| "destructible" \| "trigger"`), `is_solid` (`boolean`), `layer` (`u16`), `mask` (`u16`), `properties`. |
| `Loci.Commands.destroy_static_obstacle(obstacle_id)` | `nil` | Remove um obstáculo estático ou zona de trigger |
| `Loci.Commands.set_obstacle_property(obstacle_id, key, value)` | `nil` | Define propriedade string replicada no obstáculo |
| `Loci.Commands.set_map_bounds(min_pos, max_pos)` | `nil` | Define limites retangulares `MapBounds` (`min.x <= max.x` e `min.y <= max.y`) |

---

## 5. Consultas Físicas e Camadas de Colisão (`Loci.Physics.*`)

### `Loci.Physics.raycast(origin, direction, max_distance)`
Dispara um raio determinístico em ponto fixo contra **obstáculos estáticos sólidos (`StaticObstacle`) apenas** (não detecta entidades dinâmicas). `direction` é normalizado internamente pela engine.

Retorna `nil` se não houver colisão, ou uma tabela de impacto:
- `fraction` (`number`): Fração normalizada em `[0, max_distance]`
- `obstacle_id` (`number`): ID do obstáculo atingido
- `point_x`, `point_y` (`number`): Coordenadas de impacto no mundo
- `normal_x`, `normal_y` (`number`): Normal externa da superfície

### `Loci.Physics.get_obstacles_in_radius(pos, radius)`
Retorna um array com os `obstacle_id`s que intersectam o círculo de raio `radius` (`>= 0`, finito) centrado em `pos`.

### `Loci.Physics.Layer`
Constantes bitmask de 16 bits para `collision_layer` / `collision_mask`:

| Constante | Valor |
|---|---|
| `Loci.Physics.Layer.NONE` | `0` |
| `Loci.Physics.Layer.SOLID_WALL` | `1` (`1 << 0`) |
| `Loci.Physics.Layer.PLAYER` | `2` (`1 << 1`) |
| `Loci.Physics.Layer.TRIGGER_ZONE` | `4` (`1 << 2`) |
| `Loci.Physics.Layer.PROJECTILE` | `8` (`1 << 3`) |

Filtros padrão:
- **Player / NPC / Prop:** `layer = PLAYER`, `mask = SOLID_WALL | PLAYER | TRIGGER_ZONE | PROJECTILE`
- **Projectile:** `layer = PROJECTILE`, `mask = SOLID_WALL | PLAYER`
- **Solid Wall:** `layer = SOLID_WALL`, `mask = PLAYER | PROJECTILE`
- **Trigger Zone:** `layer = TRIGGER_ZONE`, `mask = PLAYER`

---

## 6. Callbacks de Ciclo de Vida e Intenções

Defina essas funções globais no `main.lua` (todas são opcionais).

### Partida e Timers
- `on_init()` — Chamado uma vez ao carregar o script na `Instance`.
- `on_tick(tick)` — Chamado uma vez por tick em execução (`tick` inicia em `0`).
- `on_timer_complete(timer_id)` — Chamado quando um timer criado via `Loci.Commands.start_timer` expira.

### Jogadores e Intenções de Cliente
Os quatro callbacks **rejeitáveis** abaixo podem rejeitar uma intenção retornando `false, "motivo"` (enviando um `ServerResponse` com `"rejected: <motivo>"` e o `sequence_id` original ao cliente):
- `on_player_join(entity_id)` *(rejeitável)* — Chamado quando um novo jogador entra (não é re-invocado em reconexão via Session Resume).
- `on_player_leave(entity_id)` — Chamado quando um jogador desconecta ou expira após o grace period (retorno ignorado).
- `on_move_intent(entity_id, dir_x, dir_y)` *(rejeitável)* — Chamado ao receber `MoveIntent`.
- `on_nav_intent(entity_id, target_x, target_y)` *(rejeitável)* — Chamado ao receber `MoveToPositionIntent`.
- `on_action(entity_id, ability_id, dir_x, dir_y)` *(rejeitável)* — Chamado ao receber `ActionIntent`.

### Colisões e Zonas de Trigger
- `on_collision(entity_a, entity_b)` — Colisão dinâmica entre entidades (`entity_a < entity_b`). Entidades rígidas sofrem empurrão 50/50; pares com `is_sensor == true` pulam o empurrão.
- `on_static_collision(entity_id, obstacle_id, normal_x, normal_y)` — Impacto contra `StaticObstacle` sólido com normal externa `(normal_x, normal_y)`.
- `on_boundary_collision(entity_id, normal_x, normal_y)` — Impacto contra os limites de `MapBounds` com normal interna `(normal_x, normal_y)`.
- `on_trigger_enter(entity_id, trigger_id)` — Entidade entrou em um obstáculo trigger não sólido.
- `on_trigger_stay(entity_id, trigger_id)` — Entidade permanece dentro de um obstáculo trigger não sólido.
- `on_trigger_exit(entity_id, trigger_id)` — Entidade saiu de um obstáculo trigger não sólido.

---

## 7. Exemplo Mínimo de Arena (`main.lua`)

```lua
function on_init()
    Loci.Commands.set_map_bounds({ x = -20, y = -20 }, { x = 20, y = 20 })
    Loci.Commands.spawn_static_obstacle({
        blueprint = "pillar",
        position = { x = 0, y = 0 },
        shape = "circle",
        radius = 2.5,
        is_solid = true,
    })
end

function on_player_join(entity_id)
    Loci.Commands.set_property(entity_id, "hp", "100")
    Loci.Commands.set_move_speed(entity_id, 6.0)
end

function on_move_intent(entity_id, dir_x, dir_y)
    Loci.Commands.set_velocity(entity_id, { x = dir_x * 6, y = dir_y * 6 })
end

function on_action(entity_id, ability_id, dir_x, dir_y)
    if ability_id ~= 1 then
        return false, "Habilidade desconhecida"
    end
    local pos = Loci.get_entity_position(entity_id)
    if not pos then return end

    Loci.Commands.spawn_entity({
        blueprint = "fireball",
        entity_type = "Projectile",
        position = { x = pos:x_float() + dir_x * 2.5, y = pos:y_float() + dir_y * 2.5 },
        velocity = { x = dir_x * 1.5, y = dir_y * 1.5 },
        radius = 0.5,
        lifetime_ticks = 45,
        properties = { owner = tostring(entity_id) },
    })
end

function on_static_collision(entity_id, obstacle_id, nx, ny)
    if Loci.get_entity_type(entity_id) == "Projectile" then
        Loci.Commands.destroy_entity(entity_id)
    end
end

function on_collision(entity_a, entity_b)
    if Loci.get_entity_type(entity_a) == "Projectile" then
        Loci.Commands.destroy_entity(entity_a)
    elseif Loci.get_entity_type(entity_b) == "Projectile" then
        Loci.Commands.destroy_entity(entity_b)
    end
end
```
