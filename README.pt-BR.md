# loci2d

> **Um servidor 2D multiplayer autoritativo e determinístico em Rust — pule o netcode com um SDK oficial, ou integre seu próprio cliente e stack de protocolo livremente.**
>
> *Read this in [English](README.md)*
>
> **Começando agora?** Siga o **[Tutorial de Início Rápido em 15 Minutos](docs/guides/quickstart.pt-BR.md)** (funciona com **Docker** sem instalação ou **Cargo** local).

Já engavetou uma ideia de jogo cooperativo ou PvP porque "a parte de rede é complicada demais"? É exatamente esse obstáculo que o loci2d torna opcional. Ele é um servidor de jogos 2D multiplayer autoritativo e determinístico, escrito em Rust, que você conecta com qualquer engine cliente — Godot, Love2D, Python, ou seu próprio cliente em C++/WASM. Sua engine cuida da renderização e da movimentação do jogo; o loci2d cuida da simulação, da sincronização e das regras da partida.

**Por que o loci2d?**
- **Use a engine que quiser.** O loci2d fala Protobuf sobre UDP, então não importa se seu cliente é Godot, Love2D, Python ou qualquer outra coisa — construa a experiência do jogo na ferramenta que você já domina. *(SDKs Oficiais: [SDK de Cliente Love2D](https://github.com/Loci2D/sdk-love2d))*
- **Zero netcode quando quiser — liberdade total para personalizar.** Os clientes enviam *intenções* (ex: "mover nessa direção", "usar habilidade 1") enquanto o servidor permanece 100% autoritativo. Ao usar um SDK oficial de cliente (como o [`sdk-love2d`](https://github.com/Loci2D/sdk-love2d)), você não precisa escrever netcode — sockets UDP, parsing de Protobuf, predição no cliente e interpolação de snapshots são tratados por ele. Você nunca fica preso: como o protocolo (`proto/game_packets.proto`) é aberto e documentado, é possível integrar, modificar ou reutilizar o servidor com qualquer engine, linguagem ou netcode próprio.
- **As regras do jogo vivem num script Lua sandboxed, não no servidor.** O núcleo em Rust permanece genérico — vida, times, habilidades e condições de vitória são definidas por você em Lua, sem tocar em Rust nem recompilar o servidor.
- **Determinístico por design.** Toda partida roda em matemática de ponto fixo, então a mesma partida pode ser reproduzida byte a byte em outra máquina — habilitando espectadores ao vivo, replays verificáveis e confiança de nível competitivo nos resultados.

**Pra quem é esse projeto?**
- Estudantes construindo seu primeiro jogo multiplayer sem precisar aprender rede antes
- Equipes de game jam onde cada pessoa quer trabalhar na engine em que é mais rápida
- Devs indie prototipando uma ideia multiplayer sem meses de trabalho de infraestrutura

O loci2d é agnóstico em relação à engine e flexível pra qualquer jogo 2D baseado em partidas — brawlers, arenas, protótipos cooperativos, party games.

Desde a `v0.7.0`, o servidor permite executar várias salas em uma única porta UDP com `--multi-room`. Cada sala executa sua própria simulação, tem uma fila de entrada separada e pode gravar seu próprio replay. O modo padrão continua sendo o de sala única.

A partir da `v0.7.1`, as respostas de sucesso `joined` e `resumed` incluem o campo `ServerResponse.entity_id`. Com esse ID, o cliente pode identificar seu jogador nos snapshots mesmo quando dois jogadores têm o mesmo nome. Se o campo estiver ausente ou valer zero, a resposta não informa a identidade do jogador.

---

## Como Funciona

```mermaid
sequenceDiagram
    autonumber
    participant Client as Cliente (Godot / Love2D)
    participant Server as Servidor loci2d
    participant Others as Outros Clientes

    Client->>Server: Envia Intenção: "Mover para a Esquerda"
    Note over Server: Processa Física/Tick
    Server->>Client: Transmite Estado do Mundo
    Server->>Others: Transmite Estado do Mundo
```

1. **Cliente Envia Intenção**: A engine do cliente (Godot, Love2D, etc.) não altera o estado do jogo diretamente. Ela envia uma intenção (ex: *"Mover na direção X, Y"* ou *"Usar habilidade 1"*).
2. **Servidor Processa o Tick**: O `loci2d` executa o game loop autoritativo daquela instância, valida a física/colisões e atualiza os estados das entidades.
3. **Servidor Sincroniza o Estado**: O `loci2d` envia o estado oficial do mundo de volta para todos os clientes renderizarem na tela.

---

## Arquitetura & Serialização

- **Definição de Protocolo (`proto/game_packets.proto`)**: Esquema `.proto` autoritativo definindo envelopes (`GamePacket`, `ServerPacket`), snapshots de saída (`WorldState`, `EntityState`), respostas (`ServerResponse`) e intenções extensíveis de cliente (`MoveIntent`, `MoveToPositionIntent`, `ActionIntent`, `PingIntent`, `JoinIntent`, `DisconnectIntent`).
- **Geração de Código Rust**: Executada automaticamente no tempo de compilação via `build.rs`, `prost-build` e `protoc-bin-vendored` (sem necessidade de instalação manual do `protoc`).
- **Índice da Documentação**: Veja [docs/README.md](docs/README.md) para os guias de uso separados das especificações de engenharia e roadmaps.
- **Registros de Decisão de Arquitetura (ADRs)**: Veja a [ADR 0005: Serialização Binária Multilinguagem](docs/adr/pt/0005-serializacao-binaria-multilinguagem.md) e [ADR 0006: Separação Duas Threads Rede/GameLoop](docs/adr/pt/0006-separacao-duas-threads-rede-gameloop.md) para a justificativa do design.
- **API de Scripting Lua do Servidor**: Veja [docs/guides/lua-scripting-api.pt-BR.md](docs/guides/lua-scripting-api.pt-BR.md) para a referência autoritativa de `Loci.*`, `Loci.Commands.*`, `Loci.Physics.*` e callbacks de ciclo de vida.
- **Protocolo para Clientes Customizados (Sem SDK)**: Veja [docs/guides/custom-client-protocol.pt-BR.md](docs/guides/custom-client-protocol.pt-BR.md) para a escada progressiva de 3 níveis começando pelo Nível 1 Full Snapshot (`client_capabilities = 0`).
- **Roadmap do Projeto**: Veja [docs/roadmap.pt-BR.md](docs/roadmap.pt-BR.md) para os marcos planejados e etapas de desenvolvimento.

---

## Pré-requisitos e Instalação

Ao clonar o projeto em uma **máquina nova**, certifique-se de ter os pré-requisitos instalados:

### 1. Ferramentas Necessárias
- **Compilador C / Ferramentas de Build**: Necessário para compilar as dependências de C (ex: Lua 5.4 pelo `mlua`).
- **Rust (Cargo)**: Versão **1.85+** (o projeto utiliza a edição Rust 2024).
- **LÖVE (Love2D)**: Necessário para rodar o cliente gráfico de exemplo (`examples/love2d`).

### 2. Comandos de Instalação por Sistema Operacional

#### Linux (Ubuntu / Debian / Pop!_OS)
```bash
# 1. Instalar compilador C, pkg-config e Love2D
sudo apt update
sudo apt install -y build-essential pkg-config love

# 2. Instalar Rust via rustup (caso não tenha instalado)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

# 3. Garantir Rust atualizado
rustup update stable
```

#### Linux (Arch Linux / Manjaro)
```bash
sudo pacman -S base-devel pkgconf love rustup
rustup default stable
```

#### Linux (Fedora / RHEL)
```bash
sudo dnf install -y gcc gcc-c++ make pkg-config love
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

#### macOS
```bash
# 1. Ferramentas de compilação da Apple
xcode-select --install

# 2. Instalar Love2D via Homebrew
brew install --cask love

# 3. Instalar Rust via rustup
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"
```

#### Windows
1. **Rust**: Baixe e execute o instalador em [rustup.rs](https://rustup.rs/) (selecione C++ Build Tools do Visual Studio durante a instalação).
2. **Love2D**: Baixe o instalador em [love2d.org](https://love2d.org/) ou instale via terminal: `winget install LOVE.LOVE`. Certifique-se de que o executável `love` está no seu PATH.

---

### Verificação Rápida do Ambiente
Você pode rodar o script utilitário para checar se todas as dependências estão prontas:
```bash
./tools/setup_environment.sh
```

---

## Como Rodar o Projeto

O fluxo padrão de desenvolvimento consiste em rodar o **servidor Rust** e o **cliente Love2D**:

> **Pré-requisito (Client SDK):** Antes de executar `examples/love2d` ou `./tools/run_dev.sh`, extraia `loci2d-sdk-love2d.zip` de [Loci2D/sdk-love2d Releases](https://github.com/Loci2D/sdk-love2d/releases) dentro de `examples/love2d/` (criando `examples/love2d/loci2d/` com os binários `pb` pré-compilados), ou clone [`Loci2D/sdk-love2d`](https://github.com/Loci2D/sdk-love2d) ao lado deste repositório (`git clone https://github.com/Loci2D/sdk-love2d.git ../sdk-love2d` — veja [examples/love2d/README.md](examples/love2d/README.md) para compilar `lib/pb.so` a partir do código-fonte).

### Método 1: Passo a Passo (2 Terminais)

#### Terminal 1 — Iniciar o Servidor
```bash
cargo run
```
*O servidor iniciará e escutará conexões UDP na porta `127.0.0.1:8080`.*

#### Terminal 2 — Iniciar o Cliente Love2D
```bash
love examples/love2d
```
*A janela do Love2D abrirá conectando-se automaticamente ao servidor local.*

---

### Método 2: Script Único (Linux/macOS)
Para iniciar o servidor e abrir o cliente Love2D automaticamente com um único comando:
```bash
./tools/run_dev.sh
```

### Método 3: Quickstart com Docker (Sem Instalação)
Teste o servidor (`examples/lua-template/`) e o cliente CLI interativo sem instalar Rust ou Lua:
```bash
# Terminal 1 — Subir o servidor autoritativo na porta UDP 8080
docker compose up --build

# Terminal 2 — Conectar um cliente CLI interativo
docker compose run --rm client
```
Veja o **[Tutorial de Início Rápido em 15 Minutos](docs/guides/quickstart.pt-BR.md)** para customizar habilidades e verificar replays `.loci` no Docker.

---

## Exemplos de Clientes em Várias Linguagens

Exemplos de integração de clientes e templates estão disponíveis no diretório [`examples/`](examples/):

- **[Template de Jogo em Lua (Servidor)](examples/lua-template/README.md)**: Template oficial modular em Lua 5.4 (`main.lua` + `src/`) demonstrando `require` via VFS, `Loci.Vector2`, habilidades, triggers, timers e ciclo de vida da partida.
- **[Exemplo em Love2D (Cliente Principal)](examples/love2d/README.md)**: Cliente em Lua para Love2D utilizando o [SDK oficial de Cliente Love2D (`sdk-love2d`)](https://github.com/Loci2D/sdk-love2d) renderizando movimentação 2D, estados e modo espectador em tempo real.
- **[Exemplo em Python](examples/python/README.md)**: Cliente UDP em Python utilizando a biblioteca padrão `protobuf` decodificando snapshots de `WorldState` em tempo real.
- **[Exemplo em Godot](examples/godot/README.md)**: Exemplo em GDScript para Godot 4 utilizando `PacketPeerUDP` e GDScript Protobuf para sincronização espacial.

---

## Início Rápido com Cliente CLI em Rust

Caso queira testar via linha de comando sem abrir o cliente gráfico:

### 1. Iniciar o Servidor
```bash
cargo run -- --script-path examples/lua-template/main.lua
```
O servidor vincula-se ao endereço `127.0.0.1:8080` via UDP e desserializa mensagens `GamePacket` do Protobuf.

### 2. Iniciar o Cliente CLI em Rust
Em um segundo terminal (use `--server <IP:PORTA>` para conectar em LAN):
```bash
cargo run --bin client
```

### 3. Comandos do Cliente
- `join <nome> [--token <tok>]` — Envia handshake de entrada (aceita nomes compostos como `join Ana Maria`, ou retoma sessão com `--token`)
- `resume` — Retoma a sessão usando o último nome e `session_token` salvo
- `move <dx> <dy>` — Envia intenção direcional `MoveIntent` (ex: `move 1.0 0.5`)
- `moveto <x> <y>` — Envia intenção de navegação `MoveToPositionIntent` (alias: `goto`)
- `action <id> [dx dy]` — Envia `ActionIntent` com ID da habilidade e direção opcional (ex: `action 1 1 0`)
- `status` — Inspeciona o último `WorldState` (estado da partida, globais, entidades, propriedades e obstáculos)
- `stream <on|off>` — Alterna o log contínuo de snapshots em segundo plano (padrão: desativado)
- `keepalive <on|off>` — Alterna pings automáticos de heartbeat a cada 2s (padrão: ativado)
- `spectate` — Entra no modo espectador (streaming + heartbeat)
- `ping` — Envia intenção de ping
- `leave [motivo]` — Envia intenção de desconexão sem sair do cliente
- `help` — Exibe a lista de comandos
- `quit` — Desconecta graciosamente e sai do cliente

### Sessão de Exemplo
```
Enter command: join Alice
[2026-08-08 17:30:00] Sent 16 bytes to 127.0.0.1:8080: sequence_id=0

Enter command: status
--- [World State Snapshot | Tick 30 | State: Running | Timestamp: 1723140000000] ---
  Globals: score_team_1=0, score_team_2=0, server_name=Loci2D Standard Template Arena
  Active Entities (1):
    - Entity 1 ("Alice", Player) @ (-12.0, 0.0), vel=(0.0, 0.0), r=1.50 [hp=100, in_heal_zone=false, kills=0, max_hp=100, team=1]
  Static Obstacles (2):
    - Obstacle 1 ("center_wall", AABB 4.0x8.0, solid, type=solid) @ (0.0, 0.0)
    - Obstacle 2 ("healing_zone", Circle r=4.0, trigger, type=trigger) @ (0.0, 10.0)
---------------------------------------------------------

Enter command: quit
[2026-08-08 17:30:10] Sending disconnect and shutting down...
[2026-08-08 17:30:10] Sent 22 bytes to 127.0.0.1:8080: sequence_id=1
```

---

## Sistema de Replay Determinístico & Espectador

O `loci2d` inclui um motor de gravação de partidas baseado em event sourcing, verificação determinística e transmissão para espectadores ao vivo:

```bash
# 1. Iniciar Servidor com Gravação de Partida
cargo run --bin loci2d -- --record match_01.loci

# 2. Frequência Personalizada de Checkpoints (ex: a cada 120 ticks)
cargo run --bin loci2d -- --record match_01.loci --checkpoint-interval 120

# 3. Verificação Determinística Headless (Ideal para CI, velocidade máxima)
cargo run --bin loci2d -- --replay match_01.loci --verify

# 3b. Verificar Usando Somente o Script Embarcado (ignora SCRIPT_PATH / SCRIPTS_DIR / .env)
cargo run --bin loci2d -- --replay match_01.loci --embedded-only --verify

# 4. Servidor de Transmissão para Espectadores (Transmite para Godot, Love2D, Python, CLI)
cargo run --bin loci2d -- --replay match_01.loci --broadcast 127.0.0.1:8080 --speed 1.0

# 5. Transmissão Acelerada de Replay (velocidade 2x ou 4x)
cargo run --bin loci2d -- --replay match_01.loci --broadcast 127.0.0.1:8080 --speed 2.0

# 6. Exportar Telemetria CSV (por tick e entidade) de um Replay
cargo run --bin loci2d -- --replay match_01.loci --export-csv match_01.csv
```

O encerramento normal grava um checkpoint no último tick concluído, mesmo antes do primeiro checkpoint periódico. O `--verify` exige pelo menos um checkpoint e retorna código 1 se não houver nenhum. Replays antigos continuam verificáveis até o último checkpoint gravado.

Na reprodução (`--verify`, `--export-csv`, `--broadcast`), a seleção do script segue esta precedência:
- `--embedded-only` usa somente `header.script_payload` embarcado no `.loci`, ignorando `SCRIPT_PATH` e `SCRIPTS_DIR` (inclusive valores do `.env`). Exige `--replay` e entra em conflito com `--script-path` e `--scripts-dir` na linha de comando. Um replay `v1` legado contendo apenas `script_hash` (sem payload) é rejeitado em `--embedded-only`.
- Sem `--embedded-only`, `--script-path` (ou `SCRIPT_PATH`) tem precedência; caso contrário, a descoberta automática procura `{scripts_dir}/{map_name}/main.lua` estritamente contido sob a raiz de scripts (caminhos absolutos, `..` e links simbólicos que escapem da raiz são inelegíveis e usam o payload embarcado sem rejeitar os metadados do arquivo). Se um script local elegível falhar ao carregar ou divergir de `header.script_hash`, a reprodução encerra com código `1` sem fallback.

### Verificação E2E e Cross-Architecture de Replays

Para testar o binário `loci2d` de ponta a ponta (iniciando o servidor com `--record`, scripts VFS multi-arquivo, clientes UDP reais, encerramento gracioso e `--replay --verify` a partir do payload VFS embutido):

```bash
cargo test --test cli_e2e_replay_test
```

Também é possível exportar o arquivo `.loci` gerado para validá-lo em outra arquitetura de CPU (`LOCI_E2E_ARTIFACT_OUT=match.loci cargo test --test cli_e2e_replay_test`); o GitHub Actions executa a verificação bidirecional `x86_64` ↔ `arm64` automaticamente em [`.github/workflows/ci.yml`](.github/workflows/ci.yml).

---

## Configuração do Servidor & Opções de CLI

O `loci2d` pode ser configurado através de variáveis de ambiente (ou arquivo `.env`) e argumentos de linha de comando:

### Variáveis de Ambiente (`.env`)

| Variável | Padrão | Descrição |
|---|---|---|
| `BIND_ADDR` | `127.0.0.1:8080` | IP e porta UDP de escuta do servidor autoritativo |
| `ROOM_QUEUE_CAPACITY` | `1024` | Capacidade da fila UDP por sala, de 1 a 65536 entradas |
| `TICK_RATE` | `30` | Frequência de simulação em Hz |
| `CLIENT_TIMEOUT_SECS` | `10` | Limite de inatividade antes de desconectar clientes |
| `SESSION_GRACE_PERIOD_SECS` | `30` | Período de graça mantendo o avatar para reconexão via `session_token` |
| `MAX_SPECTATORS` | `128` | Limite máximo de espectadores simultâneos |
| `SCRIPTS_DIR` | `scripts` | Diretório base dos scripts Lua de regras de arena |
| `SCRIPT_PATH` | *(nenhum)* | Caminho direto para o script Lua autoritativo (sobrescreve `SCRIPTS_DIR` e `--map`) |
| `MAP_NAME` | `default_arena` | Identificador do mapa/subpasta a ser carregado |
| `LOCI_LOG` | `info` | Nível de verbosidade dos logs (`off`, `error`, `warn`, `info`, `debug`, `trace`; também lê `RUST_LOG`) |

### Argumentos de Linha de Comando

```bash
loci2d [OPÇÕES]

OPÇÕES:
  --multi-room                 Ativa o modo multi-sala (ex.: --multi-room --no-default-room para iniciar vazio; --multi-room --max-rooms 1 para partidas sucessivas)
  --no-default-room            Inicia com zero salas (exige --multi-room, MULTI_ROOM=1 ou --playtest)
  --playtest                   Perfil endurecido de playtest online (implica --multi-room --no-default-room, captura e token obrigatórios, convites em TTY privado)
  --max-rooms <N>              Limite administrativo de salas simultâneas (padrão: 16; não ativa multi-sala sozinho)
  --room-queue-capacity <N>    Fila UDP por sala, 1..=65536 (ROOM_QUEUE_CAPACITY, padrão: 1024)
  --scripts-dir <DIR>          Diretório base contendo os scripts de mapas (padrão: scripts)
  --script-path <ARQUIVO>      Caminho explícito para o script Lua (sobrescreve --scripts-dir e --map)
  --embedded-only              Usa somente o script embarcado no arquivo --replay (ignora SCRIPT_PATH/SCRIPTS_DIR)
  --map <NOME>                 Identificador do mapa da arena (padrão: default_arena)
  --record <ARQUIVO>           Habilita gravação de partida ao vivo para um arquivo .loci
  --record-csv <ARQUIVO>       Captura telemetria CSV (por tick/entidade) durante a partida ao vivo
  --replay <ARQUIVO>           Carrega e executa um arquivo de replay .loci
  --verify                     Executa verificação determinística headless
  --export-csv <ARQUIVO>       Exporta telemetria CSV (por tick/entidade) de um arquivo --replay
  --checkpoint-interval <N>    Frequência de checkpoints em ticks (padrão: 60)
  --seed <N>                   Seed PRNG aleatória para a instância (padrão: 42)
  --speed <FLOAT>              Multiplicador de velocidade de reprodução do replay (padrão: 1.0)
  --broadcast <ADDR>           Destino de transmissão UDP para espectadores (ex: 127.0.0.1:4000)
  --log-level <NÍVEL>          Define verbosidade: off, error, warn, info, debug, trace (ou env LOCI_LOG)
  --verbose, -v                Atalho para --log-level debug
  --quiet, -q                  Atalho para --log-level warn
  --access-token <CODIGO>      Exige um token de acesso pré-provisionado (evite segredos em argumentos, histórico do shell ou gravação de sessão)
  --generate-access-token      Gera um convite após a admissão e o exibe uma vez após a publicação da sala em TTY interativo privado
  --log-file <CAMINHO>         Grava logs estruturados e auditorias RoomOutcome (sempre persistidas independente do nível; erro de escrita/flush retorna saída 1; pode coexistir com TTY privado)
  --help, -h                   Exibe esta mensagem de ajuda
```

Ao verificar se um valor coincide com uma opção reservada, a CLI desconsidera espaços nas extremidades. Os caminhos aceitos preservam os espaços originais. Para usar um arquivo cujo nome coincide com uma opção, informe um caminho explícito, como `--record ./--no-record`.

---

## Desenvolvimento Assistido por IA

O Loci2D é desenvolvido com o auxílio de agentes de codificação por IA, incluindo modelos de Google Gemini, Anthropic Claude e OpenAI GPT.

Os agentes de IA são utilizados como ferramentas de engenharia ao longo do processo de desenvolvimento, auxiliando em tarefas como:

- Implementação e refatoração de código
- Exploração de arquitetura e discussões técnicas
- Redação de documentação e especificações
- Desenvolvimento de testes e depuração
- Revisão de código e identificação de possíveis problemas

No entanto, contribuições geradas por IA não são tratadas como inerentemente corretas. Arquitetura, decisões de design, integração, validação e direção do projeto permanecem sob responsabilidade humana.

O projeto mantém documentação arquitetural explícita, ADRs, especificações e testes automatizados para ajudar a manter o desenvolvimento consistente e verificável.

A assistência de IA faz parte do fluxo de desenvolvimento, não é um substituto para a responsabilidade de engenharia.

