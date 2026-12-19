# Quickstart: Seu Primeiro Jogo Multiplayer em 15 Minutos

> 🌐 *Read in [English](quickstart.md)*
>
> 📖 *Referência da API: [API de Scripting Lua do Servidor](lua-scripting-api.pt-BR.md)*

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

Escolha a **Opção A (Docker sem instalação)** ou a **Opção B (Cargo local)**.

### Opção A — Docker sem Instalação (Recomendado)

> **Pré-requisito:** Docker com Docker Compose (`docker compose`). Não precisa instalar Rust nem Lua.

**Terminal 1 — Iniciar o servidor:**
```bash
docker compose up --build
```
O servidor sobe em `0.0.0.0:8080/udp` executando [`examples/lua-template/main.lua`](../examples/lua-template/main.lua) (`--map lua_template`).

**Terminal 2 — Conectar Jogador 1 (Cliente CLI):**
```bash
docker compose run --rm client
```
Experimente os comandos:
```text
join Alice
move 1 0
action 1 1 0
status
```

**Terminal 3 — Conectar Jogador 2 (Cliente CLI):**
```bash
docker compose run --rm client
```
Experimente:
```text
join Bob
action 2
status
```

*(Opcional)* Se você tiver o [Love2D](https://love2d.org/) e o `sdk-love2d` instalados na sua máquina, também pode rodar `love examples/love2d` para conectar em `127.0.0.1:8080` junto com os clientes CLI.

### Opção B — Cargo Local (Sem Docker)

**Terminal 1 — Iniciar o servidor:**
```bash
cargo run -- --script-path examples/lua-template/main.lua --map lua_template
```

**Terminal 2 e Terminal 3 — Conectar dois clientes:**
```bash
cargo run --bin client
```
*(Ou conecte pela rede local com `cargo run --bin client -- --server <IP_DO_SERVIDOR>:8080`.)*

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

Veja a estrutura de [`examples/lua-template/`](../examples/lua-template/):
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

### 3.2. Leia a Velocidade Atual em `my_arena/src/movement.lua`

Atualize `movement.apply_move` para ler `Loci.get_move_speed(entity_id)` em vez de usar `config.PLAYER_MOVE_SPEED` fixo:

```lua
function movement.apply_move(entity_id, dir_x, dir_y)
    local dir = movement.clamp_unit_vector(dir_x, dir_y)
    local speed = Loci.get_move_speed(entity_id) or config.PLAYER_MOVE_SPEED

    local vel = Loci.Vector2(
        dir:x_float() * speed,
        dir:y_float() * speed
    )
    Loci.Commands.set_velocity(entity_id, vel)
    return true
end
```

### 3.3. Implemente a Habilidade 3 e o Timer em `my_arena/src/skills.lua`

1. Atualize `skills.handle_timer_complete(timer_id)` para tratar tanto cooldowns quanto timers `"boost_end:<entity_id>"`:

```lua
function skills.handle_timer_complete(timer_id)
    if active_cooldowns[timer_id] then
        active_cooldowns[timer_id] = nil
        return
    end

    if string.sub(timer_id, 1, 10) == "boost_end:" then
        local entity_id = tonumber(string.sub(timer_id, 11))
        if entity_id and Loci.get_entity(entity_id) then
            Loci.Commands.set_move_speed(entity_id, config.PLAYER_MOVE_SPEED)
            Loci.Commands.set_property(entity_id, "is_boosting", "false")
            Loci.Log.info(string.format("[Skills] Entity %d Speed Boost ended", entity_id))
        end
    end
end
```

2. Adicione o bloco `config.ABILITY_BOOST` dentro de `skills.cast` logo antes de `return false, "Unknown ability"`:

```lua
    elseif ability_id == config.ABILITY_BOOST then
        Loci.Commands.set_move_speed(entity_id, config.BOOST_SPEED)
        Loci.Commands.set_property(entity_id, "is_boosting", "true")

        Loci.Commands.start_timer("boost_end:" .. tostring(entity_id), config.BOOST_DURATION_TICKS)
        active_cooldowns[cd_key] = true
        Loci.Commands.start_timer(cd_key, config.BOOST_COOLDOWN_TICKS)

        Loci.Log.info(string.format("[Skills] Entity %d activated Speed Boost!", entity_id))
        return true
```

### 3.4. Execute e Teste Sua Arena Customizada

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

No cliente CLI, execute:
```text
join Alice
action 3
move 1 0
status
```
Você verá `vel=(1.6, 0.0)` e `is_boosting=true`. Aguarde 2 segundos e rode `status` novamente — `is_boosting` volta para `false` automaticamente!

*(Em um cliente Love2D com [`sdk-love2d`](https://github.com/Loci2D/sdk-love2d), `entity.is_boosting` é convertido automaticamente para `boolean` em Lua, permitindo desenhar um rastro com `if entity.is_boosting then ... end` e disparar áudio no `loci.on_action_cast`.)*

---

## Passo 4 — Gravar, Verificar e Assistir um Replay Determinístico (~3 min)

Como o `loci2d` embute todo o VFS de `my_arena/` no cabeçalho do arquivo `.loci`, qualquer máquina (`x86_64` ou `ARM64`) pode verificar a partida sem precisar dos scripts externos.

> **Importante:** Sempre use um `--map` próprio (ex.: `--map my_arena`, diferente de `default_arena`) para que o `--verify` carregue o VFS embutido no replay em vez de `scripts/default_arena/main.lua`.

### Com Docker
```bash
# 1. Subir o servidor gravando a partida
docker compose run --rm --service-ports --use-aliases -v "$PWD/my_arena:/game:ro" server --script-path /game/main.lua --map my_arena --record /replays/my_match.loci

# 2. Jogue em outro terminal com: docker compose run --rm client
# 3. Digite 'stop' no terminal do servidor para finalizar e salvar o .loci

# 4. Verificar determinismo em modo headless
docker compose run --rm server --replay /replays/my_match.loci --verify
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

---

## Próximos Passos

- [Referência da API Lua do Servidor](lua-scripting-api.pt-BR.md) — Lista completa de `Loci.*`, `Loci.Commands.*`, `Loci.Physics.*` e callbacks.
- [README do Template Lua](../examples/lua-template/README.md) — Detalhes do template modular de referência.
- [Exemplo Love2D](../examples/love2d/README.md) & [`Loci2D/sdk-love2d`](https://github.com/Loci2D/sdk-love2d) — Crie um cliente gráfico com predição e interpolação.
- [`Loci2D/loci-arena`](https://github.com/Loci2D/loci-arena) — Jogo completo Arena 3v3 construído sobre `loci2d` + `sdk-love2d`.
