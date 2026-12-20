# ADR 0023: Demultiplexador UDP em Porta Compartilhada, Filas Limitadas e Ciclo de Vida do `RoomManager`

## Status

Proposta (Fase 7 Passo 2 — Pendente de Revisão Arquitetural)

Evolui a [ADR-0006](0006-separacao-duas-threads-rede-gameloop.md) preservando a [ADR-0002](0002-arquitetura-baseada-instancias.md), a [ADR-0009 (Emenda de 20/12/2026)](0009-estrategia-autenticacao-simplificada-auto-join.md), a [ADR-0010](0010-formato-replay-event-sourcing.md), a [ADR-0014](0014-scripting-embutido-lua-e-command-buffer.md), a [ADR-0016](0016-propriedades-de-entidade-orientadas-a-dados-e-agnosticismo.md) e a [ADR-0022](0022-protocolo-unificado-v07-multi-sala-e-sincronizacao-wan.md).

## Contexto

A [ADR-0022](0022-protocolo-unificado-v07-multi-sala-e-sincronizacao-wan.md) congelou o contrato de rede `v0.7` (`room_id`, `session_epoch`, `access_token`, snapshots delta, obstáculos em chunks e RTT via `Pong`) no Passo 1 do Bloco 1 da Fase 7. No entanto, o processo servidor ainda executa uma **única** `Instance` ligada a um `std::sync::mpsc::channel` **ilimitado**, sem rate-limiting UDP por IP, sem limite de jogadores por sala, sem ciclo de vida administrativo multi-sala e sem métricas de saúde do tick.

O Passo 2 do Bloco 1 da Fase 7 ([phase7-multi-room-and-wan-spec.md](../../roadmap-specs/phase7-multi-room-and-wan-spec.md), plano de execução em [phase7-step2-room-manager-plan.md](../../roadmap-specs/phase7-step2-room-manager-plan.md)) precisa executar múltiplas salas isoladas em paralelo em uma única porta UDP, com memória limitada, tempo de tick previsível, gravação `.loci` automática por sala e administração exclusiva do operador adequada a playtests efêmeros por convite na internet.

### Alternativas Consideradas

| Abordagem | Motivo da Escolha / Rejeição |
|---|---|
| **`std::thread` por sala + 1 thread demux UDP compartilhada + `mpsc::sync_channel` limitado (`try_send`)** | **Escolhida.** Zero novas dependências (`Cargo.toml` inalterado, builds `--offline --locked` preservados), isolamento completo da VM `mlua::Lua` por thread de sala, métricas lock-free simples e descarte estritamente não bloqueante quando uma sala sofre sobrecarga. Adequada à escala do MVP da Fase 7 (`<= 16` salas simultâneas). |
| Runtime assíncrono `tokio` + pool de tasks | Rejeitada para o Passo 2 da Fase 7. Introduzir `tokio` amplia muito a árvore de dependências, pode dificultar builds offline/reprodutíveis e mistura ticks síncronos intensivos em CPU/Lua com executores assíncronos sem resolver nenhum gargalo real em 1–16 salas. Permanece como caminho documentado de migração quando houver centenas de salas. |
| `mpsc::sync_channel` limitado com `send()` bloqueante | Rejeitada. Uma única sala travada ou sobrecarregada aplicaria contrapressão diretamente na thread receptora UDP compartilhada, prejudicando todas as salas saudáveis na mesma porta. |
| Thread única de game loop executando todas as salas em sequência | Rejeitada. Um frame Lua pesado ou overrun em uma sala atrasaria diretamente os ticks e inflaria `Pong.server_hold_us` em todas as outras salas. |

## Decisão

### 1. Modelo de Concorrência Sem Novas Dependências
- **Thread de Rede Compartilhada (`run_demux_server`):** Uma única thread de SO lê datagramas UDP do `Arc<UdpSocket>` compartilhado com timeout curto de leitura (`50 ms`), permitindo desligamento limpo (`join`) sem threads órfãs.
- **Uma Thread Dedicada por Sala:** Cada sala ativa possui sua própria `Instance`, VM `mlua::Lua` ([ADR-0014](0014-scripting-embutido-lua-e-command-buffer.md)), `GameLoop`, `ReplayRecorder` opcional ([ADR-0010](0010-formato-replay-event-sourcing.md)), `CsvTelemetryWriter` opcional e `mpsc::Receiver<InboundClientPacket>`.
- **Filas de Entrada Limitadas (`mpsc::sync_channel`):** Cada fila tem capacidade fixa (padrão `ROOM_QUEUE_CAPACITY = 1024`, deve ser `>= 1`). A thread demux **sempre** utiliza `try_send` não bloqueante. Em `TrySendError::Full`, o pacote é descartado imediatamente, incrementando `ingress_queue_dropped` da sala e `EdgeMetrics.queue_full_dropped` global. Em `TrySendError::Disconnected`, o pacote é descartado silenciosamente e contabilizado em `unknown_room_dropped`.
- **Teto Rígido de Salas:** O `RoomManager` impõe `MAX_ROOMS` (padrão `16`, deve ser `>= 1`) sobre salas em execução simultânea.

### 2. `RoutingTable` em Porta Compartilhada e Semântica de `room_id = 0`
- A thread demux mantém um `Arc<RwLock<RoutingTable>>` contendo:
  - `routes: HashMap<u64, RoomRoute>` (`tx: mpsc::SyncSender<InboundClientPacket>`, `metrics: Arc<RoomMetrics>`).
  - `default_room_id: Option<u64>`.
- **Resolução do Alias Padrão:** Pacotes de entrada com `room_id == 0` são resolvidos para `default_room_id`. Se `default_room_id` for `None`, pacotes direcionados a `0` são tratados como sala inexistente.
- **Sem Redirecionamento Silencioso ao Destruir:** Quando a sala padrão atual é destruída ou encerrada, `default_room_id` é limpo para `None` em vez de redirecionar silenciosamente tráfego legado `room_id = 0` para outra sala não relacionada.
- **Alocação e Reciclagem de IDs de Sala:** O `RoomManager` aloca IDs `u64` não zero de forma monotônica por padrão e pode aceitar opcionalmente um ID explícito não utilizado (útil para testes determinísticos e operação). Reutilizar um `room_id` destruído permanece seguro quanto à época porque `GLOBAL_SESSION_EPOCH` ([ADR-0022](0022-protocolo-unificado-v07-multi-sala-e-sincronizacao-wan.md)) atribui épocas `u32` não zero distintas em todo o processo.
- **Isolamento Cross-Room de `SocketAddr` (`A -> B`):** Cada sala mantém sua própria tabela `Instance::sessions` e `room_id`. Um cliente que sai da Sala A e entra na Sala B com o mesmo `SocketAddr` recebe um novo par `(room_id, session_epoch)`; pacotes atrasados marcados para a Sala A são descartados no roteador (se A foi fechada) ou pela validação de sala/época da Sala B.

### 3. Proteções de Borda, Anti-Amplificação e Limite de Jogadores por Sala
Alinhado à [ADR-0009 (Emenda de 20/12/2026)](0009-estrategia-autenticacao-simplificada-auto-join.md):
- **Rate Limiter Token-Bucket por IP (`IpRateLimiter`):** Aplicado na thread demux pelo `IpAddr` de origem **antes** da decodificação Protobuf, reduzindo consumo de CPU sob flood.
  - Padrões: `RATE_LIMIT_PPS = 300` pacotes/s e `RATE_LIMIT_BURST = 120` pacotes (dimensionado para suportar múltiplos jogadores atrás de um mesmo NAT/CGNAT a 30 Hz — incluindo movimento, ações, ACKs WAN a 150 ms e rajadas de sincronização de obstáculos — sem falsos positivos).
  - **Memória Limitada Contra Spoofing de IP:** A tabela é limitada a `MAX_TRACKED_IPS = 4096`. Entradas inativas há `>= 60 s` são removidas sob demanda ao inserir um novo IP; se a tabela continuar cheia, a entrada vista há mais tempo é removida para manter a memória estritamente limitada.
- **Tratamento de Pacotes Malformados:** Datagramas que falham em `GamePacket::decode` ou chegam sem `intent` são descartados silenciosamente (zero resposta UDP) e incrementam `EdgeMetrics.malformed_dropped`, com logs com limite de frequência para evitar flood em disco.
- **Política Anti-Amplificação para Sala Inexistente:**
  - Pacotes que não sejam `JoinIntent` destinados a um `room_id` inexistente/fechado são **descartados silenciosamente** e incrementam `EdgeMetrics.unknown_room_dropped`.
  - **Proposta para Revisão:** Um `JoinIntent` para `room_id` inexistente/fechado pode responder com um pequeno `ServerResponse { status: "rejected: Room not found", room_id: 0, session_epoch: 0 }` (melhor UX para erro de digitação) ou descartar silenciosamente (postura mais estrita de zero amplificação). Este rascunho recomenda a resposta curta de rejeição **apenas** após passar pelo `IpRateLimiter`, e destaca essa decisão explicitamente para revisão.
- **Limite `max_players` por Sala (`Instance`):**
  - `Instance` adiciona `max_players: Option<usize>` (`try_with_max_players`, rejeitando `0`; padrão `MAX_PLAYERS_PER_ROOM = 16` via `RoomManager`).
  - A checagem de admissão roda em `JoinIntent` **após** validar `schema_version` e `access_token` e **antes** de alocar entidade ou sessão.
  - A ocupação contabiliza `sessions.len() + disconnected_sessions.len()` (reservando vagas em grace period). Retomadas válidas via `session_token` e re-joins ativos do mesmo `SocketAddr` são **isentos** do bloqueio de sala cheia.

### 4. Ciclo de Vida, Gravação `.loci` por Sala e Retrocompatibilidade
- **Ordem Estrita de Encerramento (Rota Primeiro):** Destruir uma sala (`destroy_room(id)` ou `shutdown_all()`) segue a ordem:
  1. Remover `id` da `RoutingTable` (e limpar `default_room_id` se coincidir com `id`).
  2. Definir `running = false` na sala e descartar o `SyncSender` do roteador para cessar novas entradas.
  3. Executar `.join()` na thread da sala para que o `GameLoop` conclua o tick atual e faça flush completo dos arquivos `.loci` e CSV.
  4. Remover o handle da sala do `RoomManager`.
- **Isolamento Automático de Replay por Sala:** Quando `--replays-dir <DIR>` está configurado (ou `--record <FILE>` é informado na criação da sala), cada sala grava exclusivamente em seu próprio arquivo `.loci`. O nome automático segue `room_<id>_<mapa_sanitizado>_seed<seed>_<utc_ts_ms>.loci`, restringindo caracteres do mapa a `[a-zA-Z0-9_-]`. A gravação herda a sanitização P1.2 do Passo 1 (`access_token`, `session_token` e `client_capabilities` removidos de todo `ReplayIntentEntry`).
- **Retrocompatibilidade (Sala Única vs Multi-Sala):**
  - A inicialização padrão (sem `--multi-room` / `--no-default-room`) cria a Sala `1` como sala padrão (`room_id = 0` encaminha para `1`), preserva todas as flags atuais (`--record`, `--record-csv`, `--access-token`, `--generate-access-token`, `--script-path`, `--map`, `--seed`) e mantém os logs de startup esperados (`Bound to ...`, `Server running`).
  - No modo padrão de sala única, `MatchState::Ended` na Sala `1` encerra o processo de forma limpa (preservando os testes E2E atuais e as suítes automatizadas do `loci-arena`).
  - Em `--multi-room` (ou com `--no-default-room`), `MatchState::Ended` encerra e faz flush **apenas daquela sala**, sem derrubar o servidor nem outras salas ativas.

### 5. Métricas Lock-Free e Administração Exclusiva do Operador via Console
- **Métricas Sem Locks no Hot Path:**
  - `RoomMetrics` usa exclusivamente atômicos (`AtomicU64`/`AtomicU32`/`AtomicU8`) atualizados uma vez por tick pelo `GameLoop` da sala (zero `Mutex` em rede ou simulação): `current_tick`, `last_tick_duration_us`, `total_tick_duration_us`, `max_tick_duration_us`, `overrun_count`, `active_players`, `grace_players`, `entity_count`, `ingress_queue_dropped`, `pongs_sent`, `reported_rtt_samples`, `reported_rtt_sum_us`, `reported_rtt_max_us` e estado da sala (`Starting`, `Running`, `Ended`, `Stopping`).
  - `EdgeMetrics` contabiliza contadores globais da borda UDP: `packets_received`, `rate_limited_dropped`, `malformed_dropped`, `unknown_room_dropped` e `queue_full_dropped`.
  - O `Arc<NetworkDiagnostics>` de cada sala continua disponível para métricas de descarte de movimento (`movement_intents_received`, `stale_movement_dropped`, `duplicate_movement_dropped`).
- **Comandos de Console do Operador (apenas `stdin` — nunca expostos via UDP):**
  - `create-room`, `rooms` / `list`, `metrics [room_id]` / `stats [room_id]`, `destroy-room <id>`, `default-room <id|none>`, `help`, além dos existentes `stop` / `quit` / `exit` / `q`.
  - **Higiene de Segredos:** Valores de `access_token` fornecidos ou gerados **nunca** são gravados em `--log-file` nem em linhas estruturadas `log_info!`/`log_warn!`. Códigos gerados são impressos exclusivamente via `println!` no console do operador, e comandos brutos contendo `--access-token` nunca são ecoados nos logs.

## Consequências

**Positivas:**
- **Isolamento de Falhas e Desempenho:** Uma sala sobrecarregada ou um tick Lua lento não bloqueiam a recepção UDP nem inflam jitter/RTT nas outras salas.
- **Recursos Estritamente Limitados:** Teto de salas, filas de entrada limitadas, tabela limitada de IPs e limite de jogadores por sala evitam crescimento ilimitado de memória durante playtests por convite na internet.
- **Zero Novas Dependências e Protocolo Congelado:** `Cargo.toml` e `proto/game_packets.proto` permanecem intactos; o Passo 2 apoia-se diretamente no contrato `v0.7` do Passo 1.
- **Compatibilidade com Replay e E2E:** O modo padrão de sala única permanece compatível com `loci-arena` e os testes E2E existentes enquanto habilita operação dinâmica multi-sala via `--multi-room`.

**Negativas:**
- **Custo de Thread de SO:** Cada sala ativa consome uma thread de SO (~8 MB de stack virtual padrão). Adequado à Fase 7 (`<= 16` salas); centenas de salas simultâneas exigirão revisitar a migração assíncrona prevista na [ADR-0006](0006-separacao-duas-threads-rede-gameloop.md).
- **Acoplamento em NAT Compartilhado:** Um cliente abusivo atrás de um NAT/CGNAT compartilhado consome o mesmo token bucket dos jogadores legítimos daquele IP.
- **Administração Apenas Local:** Comandos administrativos ficam restritos ao `stdin` local na Fase 7; APIs remotas de admin e registro persistente de salas permanecem fora de escopo até a Fase 8.

## Pontos em Destaque para Revisão

1. **Ajuste do Rate Limit por IP:** Confirmar se `300 pps / burst 120` por `IpAddr` e `MAX_TRACKED_IPS = 4096` equilibram bem playtests 3v3 em NAT compartilhado versus proteção contra flood.
2. **Comportamento de `JoinIntent` para Sala Inexistente:** Confirmar se responder com `"rejected: Room not found"` (após rate limit) é aceitável frente ao descarte silencioso estrito contra amplificação.
3. **Retenção de Salas `Ended`:** Decidir se uma sala que atinge `MatchState::Ended` em `--multi-room` deve ser removida automaticamente após o flush do `.loci` (liberação limpa de vaga) ou permanecer listada como `Ended` até `destroy-room` explícito.
4. **Migração Silenciosa de `SocketAddr` (`A -> B`):** Confirmar o comportamento esperado quando um cliente muda diretamente da Sala A para a Sala B sem enviar `Disconnect` antes (a Sala A mantém a entidade até expirar timeout + grace period, enquanto a Sala B inicia uma sessão isolada).
