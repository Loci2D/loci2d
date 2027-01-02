# Quickstart: Seu Primeiro Jogo Multiplayer em 15 Minutos

> 🌐 *Read in [English](quickstart.md)*
>
> 📖 *Referência da API: [API de Scripting Lua do Servidor](lua-scripting-api.pt-BR.md) · Construindo um cliente customizado sem SDK? Veja o [Guia de Protocolo para Clientes Customizados](custom-client-protocol.pt-BR.md)*

Em 15 minutos você vai:
1. Subir um servidor autoritativo `loci2d` e conectar dois jogadores (usando **Docker** sem instalar Rust, ou **Cargo** localmente).
2. Entender as **4 Regras de Ouro** do scripting determinístico em Lua.
3. Adicionar uma habilidade customizada de **Speed Boost** (`ability_id = 3`) em Lua com estado replicado e timer de cooldown.
4. Gravar uma partida, verificar o determinismo bit a bit (replay `.loci`) e assistir em modo espectador.

---

## Objetivo e Arquitetura (~1 min)

O `loci2d` separa **simulação** de **renderização**:
- **Servidor (`loci2d` em Rust):** Executa o game loop determinístico em ponto fixo (`I16F16`, 30 Hz), rede UDP/Protobuf, colisões e gravação de replays `.loci`.
- **Regras do Jogo (`main.lua` + `src/*.lua`):** Rodam dentro de uma VM Lua 5.4 sandboxed embutida no servidor. Você define times, vida, habilidades, obstáculos e condições de vitória sem recompilar Rust.
- **Clientes (`loci2d-client` CLI ou Love2D `sdk-love2d`):** Enviam *intenções* (`join`, `move`, `action`) e renderizam os snapshots autoritativos de `WorldState`.

---

## Passo 1 — Subir o Servidor e Jogar com 2 Clientes (~3 min)

Escolha a **Opção A (Docker sem instalação)** ou a **Opção B (Cargo local)** para iniciar o servidor e dois clientes, e depois siga os comandos em comum abaixo.

### Opção A — Docker sem Instalação (Recomendado)

> **Pré-requisito:** Docker com Docker Compose (`docker compose`). Não precisa instalar Rust nem Lua.

**Terminal 1 — Iniciar o servidor:**
```bash
docker compose up --build
```
O servidor sobe em `0.0.0.0:8080/udp` executando [`examples/lua-template/main.lua`](../../examples/lua-template/main.lua) (`--map lua_template`).

**Terminal 2 e Terminal 3 — Abrir dois clientes CLI:**
```bash
docker compose run --rm client
```

*(Opcional)* Se você tiver o [Love2D](https://love2d.org/) e o `sdk-love2d` instalados na sua máquina, também pode rodar `love examples/love2d` para conectar em `127.0.0.1:8080` junto com os clientes CLI.

### Opção B — Cargo Local (Sem Docker)

**Terminal 1 — Iniciar o servidor:**
```bash
cargo run -- --script-path examples/lua-template/main.lua --map lua_template
```

**Terminal 2 e Terminal 3 — Abrir dois clientes CLI:**
```bash
cargo run --bin client
```

> **Jogando em rede local (LAN):** Por padrão, o `cargo run` escuta apenas em `127.0.0.1:8080` (loopback). Para aceitar conexões de outros dispositivos na LAN, defina `BIND_ADDR` com o IP da interface do servidor (ou `0.0.0.0:8080` em uma rede confiável) e libere a porta UDP `8080` no firewall:
> ```bash
> BIND_ADDR=0.0.0.0:8080 cargo run -- --script-path examples/lua-template/main.lua --map lua_template
> ```
> Depois conecte de outro dispositivo com `cargo run --bin client -- --server <IP_DO_SERVIDOR>:8080`.

### Jogue nos Terminais 2 e 3 (Docker ou Cargo)

1. No **Terminal 2**, entre como Alice e aguarde `New session JOINED`:
   ```text
   join Alice
   ```
2. No **Terminal 3**, entre como Bob e aguarde `New session JOINED`:
   ```text
   join Bob
   ```
3. Inspecione o estado compartilhado do mundo e teste movimento + habilidades:
   ```text
   status
   move 1 0
   action 1 1 0
   ```
   No Terminal 3, teste a Shockwave do Bob (`action 2`) e execute `status` novamente.

### O Que Esperar no `status`

```text
--- [World State Snapshot | Tick 45 | State: Running | Timestamp: ...] ---
  Globals: score_team_1=0, score_team_2=0, server_name=Loci2D Standard Template Arena
  Active Entities (2):
    - Entity 1 ("Alice", Player) @ (-12.0, 0.0), vel=(0.8, 0.0), r=1.50 [hp=100, in_heal_zone=false, kills=0, max_hp=100, team=1]
    - Entity 2 ("Bob", Player) @ (12.0, 0.0), vel=(0.0, 0.0), r=1.50 [hp=100, in_heal_zone=false, kills=0, max_hp=100, team=2]
  Static Obstacles (2):
    - Obstacle 1 ("center_wall", AABB 4.0x8.0, solid, type=solid) @ (0.0, 0.0)
    - Obstacle 2 ("healing_zone", Circle r=4.0, trigger, type=trigger) @ (0.0, 10.0)
---------------------------------------------------------
```

> **Dica:** O CLI aceita nomes compostos (`join Ana Maria`), retomada de sessão após queda (`resume`) e `join <nome> --token <tok>`.

---

## Passo 2 — As 4 Regras de Ouro do Scripting no Loci2D (~3 min)

Veja a estrutura de [`examples/lua-template/`](../../examples/lua-template/):
- `main.lua` — Roteador fino documentando todos os 14 hooks da engine (`on_init`, `on_tick`, `on_timer_complete`, `on_player_join`, `on_move_intent`, `on_action`, `on_collision`, `on_trigger_enter`, etc.).
- `src/config.lua` — Constantes, `set_map_bounds`, obstáculos/triggers estáticos, `set_global` e `start_match()`.
- `src/player.lua` — Ciclo de vida, propriedades replicadas, dano, cura, placar e `end_match()`.
- `src/movement.lua` — Validação de movimento direcional (`MoveIntent`) e navegação (`MoveToPositionIntent`).
- `src/skills.lua` — Projéteis, AoE (`Loci.get_entities_in_radius`), timers de cooldown, colisões e triggers.

Guarde estas **4 Regras de Ouro** ao editar qualquer script do servidor:

1. **Servidor Autoritativo + Intenções do Cliente:** Clientes nunca alteram posição ou HP diretamente. Eles enviam intenções; os callbacks Lua validam e podem rejeitar qualquer intenção retornando `false, "motivo"`.
2. **CommandBuffer + Overlay por Lote:** Mutações passam por `Loci.Commands.*` e só são aplicadas *após* o callback/tick terminar. Se múltiplos impactos ou eliminações ocorrerem no mesmo tick/ação, mantenha um overlay em memória (como `player.begin_batch()` em `src/player.lua`) para não ler valores antigos antes do flush.
3. **Matemática Determinística em Ponto Fixo (`Loci.Vector2`):** Use `Loci.Vector2(x, y)` (`:x_float()`, `:y_float()`, `:length()`, `:normalize()`, `:distance_to(other)`) em vez de `math.sqrt`. Atenção: `Loci.Vector2` expõe métodos `:x_float()` / `:y_float()` (não campos `.x` / `.y`).
4. **Iteração Determinística (`dpairs`) e Strings:** A função global `pairs` é `nil` no sandbox pois a ordem de tabelas hash não é determinística. Use sempre `dpairs(tbl)` para mapas (`ipairs` funciona para arrays), e passe strings (`tostring(...)`) para `set_property` / `set_global`.

---

## Passo 3 — Customize Seu Jogo: Adicione a Habilidade 3 "Speed Boost" (~5 min)

Vamos copiar o template para uma nova pasta e adicionar um **Speed Boost** (`ability_id = 3`) que dobra a velocidade do jogador por 2 segundos (`60` ticks a `30 Hz`), expõe `is_boosting = "true"` aos clientes e aplica um cooldown de 4 segundos (`120` ticks).

```bash
cp -r examples/lua-template my_arena
```

### 3.1. Adicione as Constantes em `my_arena/src/config.lua`

Adicione logo após `config.SHOCKWAVE_COOLDOWN_TICKS = 30`:

```lua
-- Ability 3: Speed Boost (buff temporário de move_speed + propriedade replicada)
config.ABILITY_BOOST = 3
config.BOOST_SPEED = 1.6
config.BOOST_DURATION_TICKS = 60
config.BOOST_COOLDOWN_TICKS = 120
```

### 3.2. Rastreie a Direção e Atualize a Velocidade em `my_arena/src/movement.lua`

`Loci.Commands.set_move_speed` altera a velocidade da navegação (`moveto`), enquanto o movimento direcional (`move`) define `entity.velocity` explicitamente a cada `MoveIntent`. Para que o Speed Boost acelere **e** desacelere um jogador em movimento imediatamente — sem cancelar um `moveto` ativo (já que `set_velocity` limpa a navegação) — substitua de `--- Handles MoveIntent` até `return movement` em `my_arena/src/movement.lua` por:

```lua
local last_move_input = {}

--- Handles MoveIntent (continuous directional input).
--- Clamps input magnitude to <= 1.0 so diagonal movement is never faster than cardinal movement.
function movement.apply_move(entity_id, dir_x, dir_y)
    local dir = movement.clamp_unit_vector(dir_x, dir_y)
    if dir:length() > 0 then
        last_move_input[entity_id] = dir
    else
        last_move_input[entity_id] = nil
    end

    local speed = Loci.get_move_speed(entity_id) or config.PLAYER_MOVE_SPEED
    local vel = Loci.Vector2(
        dir:x_float() * speed,
        dir:y_float() * speed
    )
    Loci.Commands.set_velocity(entity_id, vel)
    return true
end

--- Handles MoveToPositionIntent (click-to-move / tap-to-move).
--- Rejects targets outside the configured arena bounds.
function movement.apply_nav(entity_id, target_x, target_y)
    if target_x < config.ARENA_MIN.x or target_x > config.ARENA_MAX.x
        or target_y < config.ARENA_MIN.y or target_y > config.ARENA_MAX.y then
        return false, "Target outside arena bounds"
    end

    -- Troca do modo direcional para navegação para que buffs não cancelem o moveto
    last_move_input[entity_id] = nil
    Loci.Commands.set_navigation_target(entity_id, Loci.Vector2(target_x, target_y))
    return true
end

--- Recalcula a velocidade direcional ativa com a nova velocidade explícita
--- (sem reler valores pré-flush do CommandBuffer e sem afetar entidades paradas ou em moveto).
function movement.refresh_directional_speed(entity_id, new_speed)
    local dir = last_move_input[entity_id]
    if not dir then
        return
    end
    local vel = Loci.Vector2(
        dir:x_float() * new_speed,
        dir:y_float() * new_speed
    )
    Loci.Commands.set_velocity(entity_id, vel)
end

function movement.cleanup_player(entity_id)
    last_move_input[entity_id] = nil
end

return movement
```

### 3.3. Limpe a Direção no Respawn em `my_arena/src/player.lua`

Se um jogador for eliminado durante o Speed Boost, `player.respawn` zera `entity.velocity` para `(0, 0)`. Sem limpar `last_move_input`, a expiração do timer após o respawn reaplicaria a velocidade direcional anterior à morte. Substitua `player.respawn` (de `--- Teleports a player back to their team spawn` até o `end` da função) por:

```lua
local movement = require("src.movement")

--- Teleports a player back to their team spawn, clears directional input, and restores full HP.
function player.respawn(entity_id)
    local team_num = tonumber(Loci.get_entity_property(entity_id, "team")) or 1
    local spawn = player.get_team_spawn(team_num)

    movement.cleanup_player(entity_id)
    write_hp(entity_id, config.INITIAL_HP)
    Loci.Commands.set_velocity(entity_id, Loci.Vector2(0, 0))
    Loci.Commands.set_position(entity_id, Loci.Vector2(spawn.x, spawn.y))
end
```

### 3.4. Implemente a Habilidade 3 e o Timer em `my_arena/src/skills.lua`

1. Substitua `skills.handle_timer_complete` e `skills.cleanup_player` para que `boost_end:<entity_id>` restaure `config.PLAYER_MOVE_SPEED`, atualize qualquer movimento direcional ativo e volte `is_boosting` para `"false"`:

```lua
--- Limpa um cooldown ou restaura a velocidade base quando um timer determinístico expira.
function skills.handle_timer_complete(timer_id)
    if active_cooldowns[timer_id] then
        active_cooldowns[timer_id] = nil
        return
    end

    if string.sub(timer_id, 1, 10) == "boost_end:" then
        local entity_id = tonumber(string.sub(timer_id, 11))
        if entity_id and Loci.get_entity(entity_id) then
            Loci.Commands.set_move_speed(entity_id, config.PLAYER_MOVE_SPEED)
            movement.refresh_directional_speed(entity_id, config.PLAYER_MOVE_SPEED)
            Loci.Commands.set_property(entity_id, "is_boosting", "false")
            Loci.Log.info(string.format("[Skills] Entity %d Speed Boost ended", entity_id))
        end
    end
end

--- Limpa cooldowns pendentes e estado de movimento ao desconectar o jogador.
function skills.cleanup_player(entity_id)
    movement.cleanup_player(entity_id)
    local prefix = "cd:" .. tostring(entity_id) .. ":"
    for timer_id, _ in dpairs(active_cooldowns) do
        if string.sub(timer_id, 1, #prefix) == prefix then
            active_cooldowns[timer_id] = nil
        end
    end
end
```

2. Substitua o final de `skills.cast` (do `Loci.Log.info(...)` da Shockwave até `return false, "Unknown ability"` e `end`) pelo bloco abaixo. Repare que o `elseif ability_id == config.ABILITY_BOOST` entra **logo após o `return true` da Shockwave e antes do `end` que fecha a cadeia `if`/`elseif`**:

```lua
        Loci.Log.info(string.format("[Skills] Entity %d cast Shockwave (%d targets scanned)", entity_id, #nearby))
        return true
    elseif ability_id == config.ABILITY_BOOST then
        Loci.Commands.set_move_speed(entity_id, config.BOOST_SPEED)
        movement.refresh_directional_speed(entity_id, config.BOOST_SPEED)
        Loci.Commands.set_property(entity_id, "is_boosting", "true")

        Loci.Commands.start_timer("boost_end:" .. tostring(entity_id), config.BOOST_DURATION_TICKS)
        active_cooldowns[cd_key] = true
        Loci.Commands.start_timer(cd_key, config.BOOST_COOLDOWN_TICKS)

        Loci.Log.info(string.format("[Skills] Entity %d activated Speed Boost!", entity_id))
        return true
    end

    return false, "Unknown ability"
end
```

### 3.5. Execute e Teste Sua Arena Customizada

> **Antes de trocar de servidor (libere a porta UDP `8080`):**
> 1. Saia dos clientes CLI abertos com `quit`.
> 2. Encerre o servidor do Passo 1: pressione `Ctrl+C` no Terminal 1 se iniciou com `docker compose up --build` (ou rode `docker compose stop server` em outro terminal), ou digite `stop` se iniciou com `cargo run`. Aguarde o encerramento antes de subir `my_arena`.

**Com Docker:**
```bash
docker compose run --rm --service-ports --use-aliases -v "$PWD/my_arena:/game:ro" server --script-path /game/main.lua --map my_arena
```
Em outro terminal:
```bash
docker compose run --rm client
```

**Ou com Cargo:**
```bash
cargo run -- --script-path my_arena/main.lua --map my_arena
# Em outro terminal:
cargo run --bin client
```

No cliente CLI, execute (usando `move 0 0.1` para Alice se mover na vertical sem bater na parede central):
```text
join Alice
move 0 0.1
action 3
status
```
O CLI exibe velocidades arredondadas para uma casa decimal, então você verá `vel=(0.0, 0.2)` (`0.16` internamente) e `is_boosting=true`. Aguarde 2 segundos sem enviar outro `move` e rode `status` novamente — `vel` volta para `(0.0, 0.1)` (`0.08` internamente) e `is_boosting` muda para `false` automaticamente!

*(Em um cliente Love2D com [`sdk-love2d`](https://github.com/Loci2D/sdk-love2d), `entity.is_boosting` é convertido automaticamente para `boolean` em Lua, permitindo desenhar um rastro com `if entity.is_boosting then ... end` e disparar áudio no `loci.on_action_cast`.)*

---

## Passo 4 — Gravar, Verificar e Assistir um Replay Determinístico (~3 min)

Como o `loci2d` embute todo o VFS de `my_arena/` no cabeçalho do arquivo `.loci`, qualquer máquina (`x86_64` ou `ARM64`) pode verificar a partida sem precisar dos scripts externos.

> **Antes de gravar (libere a porta UDP `8080`):**
> Saia dos clientes CLI abertos com `quit` e encerre o servidor do Passo 3.5 digitando `stop` no terminal do servidor (ou pressionando `Ctrl+C`) e aguardando `Shutdown complete`.
>
> **Importante:** Sempre use um `--map` próprio (ex.: `--map my_arena`, diferente de `default_arena`) para que o `--verify` carregue o VFS embutido no replay em vez de `scripts/default_arena/main.lua`.

### Com Docker
```bash
# 1. Subir o servidor gravando a partida
docker compose run --rm --service-ports --use-aliases -v "$PWD/my_arena:/game:ro" server --script-path /game/main.lua --map my_arena --record /replays/my_match.loci

# 2. Jogue no Terminal 2 com: docker compose run --rm client (tente join Alice, move 0 0.1, action 3, quit)
# 3. Digite 'stop' no terminal do servidor para finalizar e salvar o .loci

# 4. Verificar determinismo em modo headless
docker compose run --rm server --replay /replays/my_match.loci --verify

# 5. Transmitir o replay para espectadores (Terminal 1)
docker compose run --rm --use-aliases server \
  --replay /replays/my_match.loci \
  --broadcast 0.0.0.0:8080 \
  --speed 1.0

# 6. Assistir ao vivo em modo espectador (Terminal 2)
docker compose run --rm client \
  --server server:8080 --spectate
```

### Com Cargo Local
```bash
# 1. Gravar a partida
cargo run -- --script-path my_arena/main.lua --map my_arena --record my_match.loci
# Jogue com 'cargo run --bin client' e digite 'stop' no terminal do servidor

# 2. Verificar determinismo em modo headless
cargo run -- --replay my_match.loci --verify

# 3. Transmitir o replay para espectadores em velocidade 2x
cargo run -- --replay my_match.loci --broadcast 127.0.0.1:8080 --speed 2.0
# Em outro terminal:
cargo run --bin client -- --spectate
```

Você verá:
`✅ Replay Verification Passed: ... ticks, ... frames, ... checkpoints verified.`
E no modo espectador verá os eventos `ActionBroadcast` ao vivo (incluindo `ability=3`) e os snapshots de `WorldState`.

---

## Próximos Passos

- [Referência da API Lua do Servidor](lua-scripting-api.pt-BR.md) — Lista completa de `Loci.*`, `Loci.Commands.*`, `Loci.Physics.*` e callbacks.
- [README do Template Lua](../../examples/lua-template/README.md) — Detalhes do template modular de referência.
- [Exemplo Love2D](../../examples/love2d/README.md) & [`Loci2D/sdk-love2d`](https://github.com/Loci2D/sdk-love2d) — Crie um cliente gráfico com predição e interpolação.
- [`Loci2D/loci-arena`](https://github.com/Loci2D/loci-arena) — Jogo completo Arena 3v3 construído sobre `loci2d` + `sdk-love2d`.
