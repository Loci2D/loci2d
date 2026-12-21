# ADR 0023: Demultiplexador UDP em Porta Compartilhada, Filas Limitadas e Ciclo de Vida do `RoomManager`

## Status

Proposta (Fase 7 Passo 2 — Rev. 3, Pendente de Revisão Arquitetural Final)

Evolui a [ADR-0006](0006-separacao-duas-threads-rede-gameloop.md) preservando a [ADR-0002](0002-arquitetura-baseada-instancias.md), a [ADR-0009 (Emenda de 20/12/2026)](0009-estrategia-autenticacao-simplificada-auto-join.md), a [ADR-0010](0010-formato-replay-event-sourcing.md), a [ADR-0014](0014-scripting-embutido-lua-e-command-buffer.md), a [ADR-0016](0016-propriedades-de-entidade-orientadas-a-dados-e-agnosticismo.md), a [ADR-0017](0017-maquina-de-estados-do-ciclo-de-vida-e-timers-deterministicos.md) e a [ADR-0022](0022-protocolo-unificado-v07-multi-sala-e-sincronizacao-wan.md).

## Contexto

A [ADR-0022](0022-protocolo-unificado-v07-multi-sala-e-sincronizacao-wan.md) congelou o contrato de rede `v0.7` (`room_id`, `session_epoch`, `access_token`, snapshots delta, obstáculos em chunks e RTT via `Pong`) no Passo 1 do Bloco 1 da Fase 7 (mergeado em `develop` no commit `d07279e`, PR #74). Contudo, o servidor ainda executa uma **única** `Instance` alimentada por um `std::sync::mpsc::channel` **ilimitado**, com descarte silencioso de erros de autosave (`let _ = recorder.save_to_file(path)` em `src/game_loop/tick.rs`), sem rate limiter UDP por IP, sem teto de jogadores por sala, sem persistência de telemetria por sessão e sem ciclo de vida multi-sala.

Na Fase 6.5 ([phase6.5-validation-report.pt-BR.md](../../phase6.5-validation-report.pt-BR.md)), os replays automatizados passaram, mas a sessão física 3v3 em LAN ficou sem os arquivos `.loci` e sem telemetria de rede. O Passo 2 do Bloco 1 da Fase 7 ([phase7-multi-room-and-wan-spec.md](../../roadmap-specs/phase7-multi-room-and-wan-spec.md); plano de execução em [phase7-step2-room-manager-plan.md](../../roadmap-specs/phase7-step2-room-manager-plan.md)) precisa fechar essa lacuna de evidência empírica para playtests 3v3 online por convite em uma única porta UDP.

Ao longo desta ADR:
- **Requisito da spec** identifica obrigações já firmadas em [phase7-multi-room-and-wan-spec.md](../../roadmap-specs/phase7-multi-room-and-wan-spec.md) ou ADRs aceitas.
- **Proposta de rascunho** identifica escolhas de desenho do Passo 2 submetidas à aprovação humana.
- **Depende de medição** identifica valores numéricos provisórios até validação empírica no host alvo.

### Divergência em Relação à Redação do Roadmap

A linha 118 de `docs/roadmap.md` (`docs/roadmap.pt-BR.md`) menciona executar salas em *"threadpool / async worker tasks"*. Esta ADR mantém intencionalmente **uma thread de SO dedicada por sala ativa** (alinhada ao modelo transitório em `std` da [ADR-0006](0006-separacao-duas-threads-rede-gameloop.md)) em vez de threadpool ou runtime assíncrono `tokio`. Com VMs `mlua::Lua` isoladas por sala e teto administrativo de `<= 16` salas simultâneas no MVP, threads dedicadas evitam novas dependências e interferência de agendamento entre salas. **Alinhamento futuro do roadmap:** após a aprovação da ADR-0023, `docs/roadmap.md` e `docs/roadmap.pt-BR.md` serão atualizados em commit separado para priorizar os objetivos arquiteturais (execução concorrente, isolamento de estado e filas limitadas), deixando a estratégia específica de concorrência sob responsabilidade desta ADR. **Gatilho de revisão:** reavaliar threadpool ou `tokio` caso um único host precise sustentar `> 32–64` salas simultâneas, centenas de salas ociosas ou caso o custo de threads/memória exceda o orçamento do host alvo.

### Alternativas Consideradas

| Abordagem | Motivo da Escolha / Rejeição |
|---|---|
| **`std::thread` por sala + 1 thread demux UDP compartilhada + `mpsc::sync_channel` limitado (`try_send`) + thread reaper dedicada** | **Escolhida (proposta de rascunho).** Zero novas dependências (`Cargo.toml` inalterado, builds `--offline --locked` preservados), isolamento completo da VM `mlua::Lua` por thread de sala, consumo FIFO determinístico com orçamento por tick, descarte não bloqueante sob sobrecarga e coleta automática independente de `stdin`. |
| Runtime assíncrono `tokio` + pool de tasks | Rejeitada para o Passo 2 da Fase 7. Amplia significativamente a árvore de dependências, dificulta builds offline/reprodutíveis e mistura ticks síncronos intensivos em CPU/Lua com executores assíncronos sem resolver gargalo real em `<= 16` salas. Permanece como caminho futuro de migração previsto na [ADR-0006](0006-separacao-duas-threads-rede-gameloop.md). |
| `mpsc::sync_channel` limitado com `send()` bloqueante | Rejeitada. Uma sala travada ou sobrecarregada aplicaria contrapressão diretamente na thread receptora UDP compartilhada, prejudicando salas saudáveis na mesma porta. |
| Thread única de game loop executando todas as salas em sequência | Rejeitada. Um frame Lua pesado, autosave ou overrun em uma sala atrasaria ticks e inflaria `Pong.server_hold_us` em todas as demais salas. |

## Decisão

### 1. Concorrência, Orçamento por Tick e Escopo de Lock

- **Thread de Rede Compartilhada (`run_demux_server`):** Uma thread de SO lê datagramas do `Arc<UdpSocket>` compartilhado com timeout curto de leitura (`50 ms`), permitindo `join()` limpo no encerramento sem threads órfãs.
- **Uma Thread Dedicada por Sala Ativa:** Cada sala possui sua própria `Instance`, VM `mlua::Lua` ([ADR-0014](0014-scripting-embutido-lua-e-command-buffer.md)), `GameLoop`, `ReplayRecorder` opcional ([ADR-0010](0010-formato-replay-event-sourcing.md)), `CsvTelemetryWriter` opcional, `SessionTelemetryTracker` e `mpsc::Receiver<InboundClientPacket>`.
- **Filas de Entrada Limitadas (`mpsc::sync_channel`):** *(Requisito da spec + valor inicial aprovado)* Cada fila tem capacidade fixa (`ROOM_QUEUE_CAPACITY = 1024`, validado `>= 1`). A thread demux **sempre** usa `try_send` não bloqueante.
  - Em `TrySendError::Full`: descarta imediatamente, incrementando `ingress_queue_dropped` da sala e `EdgeMetrics.queue_full_dropped` global.
  - Em `TrySendError::Disconnected`: descarta silenciosamente e incrementa `EdgeMetrics.unknown_room_dropped`.
- **Orçamento de Consumo por Tick:** *(Valor inicial aprovado, configurável e sujeito à validação empírica)* Uma fila limitada limita o estoque, mas não o trabalho por iteração caso o produtor continue repondo mensagens enquanto a sala consome (como no `while let Ok(pkt) = intent_rx.try_recv()` atual em `src/game_loop/tick.rs`). Cada tick consome em FIFO **no máximo `MAX_PACKETS_PER_TICK`** pacotes (`256`, validado `>= 1`). O excedente permanece na fila para os ticks seguintes até atingir a capacidade. Ao fechar a sala, pacotes restantes não lidos são descartados e nunca aplicados após o tick terminal.
- **Escopo Estrito do Lock da `RoutingTable`:** *(Proposta de rascunho)* O lock de escrita de `Arc<RwLock<RoutingTable>>` é mantido **apenas** em inserção, remoção O(1) de rotas ou atualização de `default_room_id` — **nunca** durante carga/bundle Lua, reserva de arquivos de captura, serialização/flush `.loci`/CSV ou `thread::JoinHandle::join()`.
- **Medição de Overrun e Atraso de Tick:** *(Proposta de rascunho)* A duração do tick e `overrun_count` são medidos em relação a `1 / tick_rate` (`33,33 ms` a `30 Hz`), abrangendo **dreno de entrada, simulação, autosave/I/O de checkpoint, flush de telemetria de sessão e broadcast UDP** (não apenas física). `RoomMetrics` também registra o intervalo/atraso entre inícios de tick (`last/max_tick_interval_us`) para tornar visível contenção do escalonador.
- **Escopo Realista de Isolamento:** Threads dedicadas e filas limitadas eliminam bloqueio **lógico** de lock e fila entre salas. Porém, **núcleos de CPU, escalonador do SO, I/O de disco e o socket UDP compartilhado continuam sendo recursos físicos compartilhados**. Em particular, `ReplayRecorder::save_to_file` (`src/replay/recorder.rs`) mantém o histórico inteiro em memória e reserializa o `ReplayFile` completo a cada autosave de checkpoint. Para o MVP, a contenção física é limitada operacionalmente por `MAX_ROOMS`, `MAX_PLAYERS_PER_ROOM`, `MAX_PACKETS_PER_TICK` e duração limitada do playtest, devendo ser verificada empiricamente no host alvo (*depende de medição*).

### 2. `RoutingTable` em Porta Compartilhada, `room_id = 0`, IDs Reciclados e Isolamento `A -> B`

- **Estrutura de Roteamento:** `RoutingTable` mapeia entradas `room_id: u64` não zero ativas para `RoomRoute { tx: mpsc::SyncSender<InboundClientPacket>, metrics: Arc<RoomMetrics> }`, mais `default_room_id: Option<u64>`.
- **Resolução do Alias `0`:** Pacotes com `room_id == 0` são roteados estritamente para `default_room_id`. Se `default_room_id` for `None`, o alias `0` é tratado como sala inexistente. Ao fechar ou destruir a sala padrão, `default_room_id` volta para `None` — nunca redireciona silenciosamente para outra sala.
- **Alocação e Reciclagem de IDs de Sala:** Por padrão, o `RoomManager` aloca IDs `u64` não zero de forma monotônica, podendo aceitar ID explícito não utilizado para testes ou operação. IDs só voltam a ficar disponíveis **após** o `join()` e coleta do worker anterior. Para sessões `v0.7` estabelecidas, `GLOBAL_SESSION_EPOCH` ([ADR-0022](0022-protocolo-unificado-v07-multi-sala-e-sincronizacao-wan.md)) garante épocas `u32` não zero distintas entre recriações. **Ressalva preservada da ADR-0022:** pacotes sem época (clientes legados com `client_capabilities == 0` e handshakes `JoinIntent`) não possuem isolamento por época; recriações online **devem** rotacionar o `access_token` para impedir que convites antigos entrem na nova sala.
- **Sessões Independentes em `A -> B` Sem `Disconnect`:** Não existe tabela global de migração por `SocketAddr`. O cliente deve enviar `Disconnect` ao sair da Sala A. Se a saída se perder ou for omitida ao entrar na Sala B, a Sala A mantém a sessão até expirar `client_timeout_secs + grace_period_secs` (`10 s + 30 s = ~40 s` nos padrões atuais de `src/config.rs`). Durante essa janela, tráfego válido para A ainda pode afetar A, mas **nunca** B.

### 3. Proteções de Borda, Anti-Amplificação, Perfil de Playtest e `max_players`

Em conformidade com a [ADR-0009 (Emenda de 20/12/2026)](0009-estrategia-autenticacao-simplificada-auto-join.md):

- **Rate Limiter Token-Bucket por IP (`IpRateLimiter`):** *(Requisito da spec; valores numéricos provisórios — depende de medição)* Aplicado em `run_demux_server` pelo `IpAddr` de origem **antes** da decodificação Protobuf para reduzir CPU sob flood.
  - Padrões provisórios: `RATE_LIMIT_PPS = 300` pkt/s, `RATE_LIMIT_BURST = 120` pacotes, `MAX_TRACKED_IPS = 4096`.
  - **Dimensionamento para NAT Compartilhado:** Seis clientes enviando 30 movimentos/s mais ACKs WAN `PingIntent` a cada 150 ms já somam ~220 pps antes de ações e sincronização de obstáculos; a 60 movimentos/s (ex.: `MovementSync` da Arena reagindo a trocas rápidas de vetor), seis clientes chegam a ~360 pps apenas em movimento. Esses valores **não** são definitivos até medição com 6 clientes reais no mesmo IP (exigindo zero descartes legítimos no perfil alvo).
  - **Memória Limitada Contra Spoofing de IP:** Ao inserir um novo IP com a tabela cheia, entradas ociosas há `>= 60 s` são removidas sob demanda; se continuar cheia, remove-se a entrada vista há mais tempo, mantendo o mapa estritamente limitado a `MAX_TRACKED_IPS`.
- **Pacotes Malformados:** Datagramas com falha em `GamePacket::decode` ou sem `intent` são descartados silenciosamente (zero bytes de saída), incrementam `EdgeMetrics.malformed_dropped` e geram logs de aviso com limite de frequência.
- **Política Anti-Amplificação para Sala Inexistente:** *(Decisão resolvida)* Pacotes destinados a um `room_id` inexistente ou encerrado — **incluindo `JoinIntent`** — são **descartados silenciosamente**, incrementando `EdgeMetrics.unknown_room_dropped`. Isso garante zero amplificação e impede enumeração de IDs no playtest online. Rejeições explícitas via `ServerResponse` permanecem preservadas para **salas existentes** quando o `access_token` for inválido/ausente ou quando `max_players` estiver lotado. Tentativas limitadas de join e mensagem amigável de falha de conexão no SDK pertencem ao Bloco 2.
- **Perfil Endurecido de Playtest Online (`--playtest` / `PLAYTEST_MODE=1`):** *(Proposta de rascunho)* Elimina salas abertas por omissão em sessões online por convite, sem alterar a UX local/LAN de sala única:
  - Implica `--multi-room` e `--no-default-room` (inicia com **zero** salas; a Sala 1 nunca é criada aberta).
  - Rejeita combinações ambíguas no startup (`--no-default-room` ou `--playtest` com flags exclusivas da sala inicial `--record`, `--record-csv`, `--access-token` ou `--generate-access-token`; `--playtest` com `--no-record`).
  - Torna obrigatória a captura por sala (`--replays-dir`, padrão `./replays`) e proíbe `--no-record`.
  - Exige `access_token` não vazio em todo `create-room` no modo `--playtest` (gerando código aleatório de 16 caracteres hex se `--access-token` for omitido; nunca permite sala aberta).
  - Permite `default-room <id>` (alias `room_id = 0`) **somente** quando a sala `<id>` possuir `access_token` configurado.
- **`max_players` por Sala (`Instance`):** *(Requisito da spec; agnóstico ao jogo conforme [ADR-0016](0016-propriedades-de-entidade-orientadas-a-dados-e-agnosticismo.md))*
  - `Instance` adiciona `max_players: Option<usize>` (`try_with_max_players`, rejeitando `0`). O `RoomManager` usa padrão `MAX_PLAYERS_PER_ROOM = 16`. Limites específicos de jogo (como **6 jogadores** para o 3v3 da `loci-arena`) são passados via configuração (`--max-players 6`), nunca fixados para a Arena em Rust.
  - Verificado em `JoinIntent` **após** `schema_version` e `access_token` e **antes** de alocar entidade ou sessão. A ocupação soma `sessions.len() + disconnected_sessions.len()` (preservando vagas em grace period); retomadas válidas via `session_token` e re-joins ativos do mesmo `SocketAddr` são isentos.
- **Entrega Segura de Convites e Ambientes do Playtest:** *(Decisão resolvida)* Os ambientes candidatos ao playtest são:
  1. **VPS Oracle Cloud Always Free**, operada via SSH + `tmux`.
  2. **Servidor doméstico dedicado** (`Intel Core i3-2120`, `8 GB RAM`), operado localmente ou via SSH + `tmux` com exposição UDP temporária pelo roteador.
  O Docker (`docker-compose.yml`, onde apenas `client` habilita `stdin_open`/`tty`) permanece destinado à documentação e ao desenvolvimento local, fora do escopo operacional do playtest. Como `src/logging.rs` envia logs `Info` para `stdout`, a entrega de convites na Etapa 2 ocorre **exclusivamente pelo terminal interativo privado (TTY) do operador**, sob estas regras estritas:
  - Gerar automaticamente um novo `access_token` aleatório a cada `create-room` no perfil `--playtest` (salvo quando um token explícito for informado).
  - **Recusar a emissão de convites quando `stdout` estiver redirecionado / não-TTY no perfil `--playtest`** (falhar a criação da sala de forma limpa em vez de vazar códigos em pipes ou arquivos de log redirecionados).
  - Nunca registrar convites em logs estruturados (`--log-file` / macros de log), arquivos de captura (`.loci`) ou telemetria de sessão (`.sessions.jsonl`), e nunca ecoar linhas brutas do console contendo `--access-token`.
  - Nunca exibir convites nos comandos `rooms`, `metrics` ou `rooms --history`.
  - A emissão em arquivo (`--invite-out`) foi **adiada** para fora da Etapa 2 como possibilidade futura caso surja demanda de operação automatizada ou supervisionada; nenhuma API remota de admin é adicionada.

### 4. Ciclo de Vida, Thread Reaper Dedicada, Captura Obrigatória e PR #75

- **Criação em Duas Fases e Rollback em Falha:** *(Proposta de rascunho)*
  1. Validar configuração antes de reservar recursos (`tick_rate >= 1`, `max_players >= 1`, `room_queue_capacity >= 1`, regras de `access_token`, `active_rooms < max_rooms`, `room_id` não zero e livre).
  2. Reservar vaga e `room_id` no estado `Starting` (fora do lock da `RoutingTable`).
  3. Iniciar a thread worker para carregar/empacotar scripts Lua e **reservar atomicamente** arquivos exclusivos de captura via `OpenOptions::create_new(true)` (nunca truncando arquivos existentes, inclusive em `--record` explícito).
  4. Em `InitAck::Ok`, publicar `RoomRoute` na `RoutingTable` (lock curto de escrita) e mudar para `Running`.
  5. Em `InitAck::Err` (falha Lua, caminho inválido, diretório sem escrita, colisão de arquivo), fazer `join()` fora dos locks, remover eventual arquivo vazio criado por essa tentativa falha, liberar vaga e `room_id` e retornar erro explícito sem publicar rota nem anunciar sucesso.
- **Thread Reaper Dedicada (Independente de `stdin`):** *(Proposta de rascunho)* Workers **nunca** chamam `process::exit`. Imediatamente antes de encerrar (por `MatchState::Ended`, `FatalError` ou parada explícita), o worker envia `RoomCompletion` em um canal `mpsc` interno. Uma thread reaper dedicada:
  1. Remove imediatamente a rota da `RoutingTable` (limpando `default_room_id` se coincidir).
  2. Faz `join()` na thread worker fora dos locks para garantir flush completo de `.loci`, CSV e `.sessions.jsonl`.
  3. Libera vaga ativa e `room_id` **apenas após** concluir o `join()`.
  4. Registra um resumo limitado de metadados `RoomOutcome` (`MAX_FINISHED_HISTORY = 64`, valor inicial aprovado) contendo `{ server_run_id, match_seq, room_id, map_name, reason, final_tick, ticks_executed, replay_path, telemetry_path, capture_error, finished_at_utc_ms }` sem reter VM Lua, rota ou vaga ativa. **Invariante de falha persistente:** a remoção de um `RoomOutcome` antigo do histórico circular **nunca** deve apagar o indicador global persistente `has_capture_or_fatal_error` do `RoomManager` que força a saída do processo com código diferente de zero (`1`).
  - No **modo padrão de sala única**, o reaper sinaliza o coordenador principal ao concluir a Sala `1` para que `main()` encerre de forma limpa (código `0`, ou `1` em `FatalError` / `capture_error`), preservando os testes E2E atuais e as suítes da `loci-arena`.
  - Em **`--multi-room` / `--playtest`**, `MatchState::Ended` recolhe **apenas aquela sala** automaticamente, sem depender de comandos no console nem derrubar salas vizinhas.
- **Encerramento Global (`stop` / `quit` / `exit` / `q` / `SIGINT`):** Remover **todas** as rotas da `RoutingTable` primeiro, marcar `running = false` e descartar todos os `SyncSender` simultaneamente, depois aguardar `join()` de todos os workers, do reaper e da thread demux. O processo retorna `0` somente se o encerramento concluir sem erro fatal ou de captura em nenhuma sala; caso contrário registra o resumo e sai com código `1`.
- **Captura Obrigatória em Multi-Sala e Visibilidade de Erros:** *(Requisito da spec + proposta de rascunho)*
  - **Modo padrão de sala única:** `--record` permanece opcional por retrocompatibilidade.
  - **Modo `--multi-room`:** `--replays-dir` assume padrão `./replays` (sobrescrevível; `--no-record` permitido fora de `--playtest`).
  - **Modo `--playtest`:** captura é **obrigatória**; `--no-record` é rejeitado no startup e em `create-room`.
  - **Nomeação Sem Colisão:** Arquivos automáticos incluem `server_run_id` (identificador único da execução do servidor) + `match_seq` monotônico + `room_id` + mapa sanitizado (`[a-zA-Z0-9_-]`) + `seed`: `run_<run_id>_match_<match_seq>_room_<id>_<map>_seed<seed>.loci` (com arquivo irmão `.sessions.jsonl`).
  - **Reserva Atômica e Propagação de Erros de Escrita:** Reservar caminhos com `create_new(true)` antes de publicar rotas; gravar autosaves e flush final atomicamente via arquivo temporário + rename sobre o caminho reservado (corrigindo o `let _ = recorder.save_to_file(path)` silencioso atual em `src/game_loop/tick.rs`). Qualquer erro de autosave ou flush final marca `RoomMetrics.capture_failed`, grava `capture_error` em `rooms` / `metrics` / `RoomOutcome`, emite log `ERROR` e força saída com código `1` no encerramento.
  - **Sanitização Herdada do Passo 1:** `access_token`, `session_token` e `client_capabilities` continuam removidos dos registros `ReplayIntentEntry` do `.loci`.
- **Dependência do PR #75 (`fix/replay-checkpoints-v07-determinism`):** Em `2026-12-20`, o PR #75 está **`OPEN`** contra `develop` (`d07279e`), ou seja, `develop` ainda aceita `--verify` com zero checkpoints e perde eventos após o último checkpoint no desligamento limpo. A implementação do Passo 2 **deve** partir da integração do PR #75 (ou garantir checkpoint terminal equivalente, commit após simulação bem-sucedida e rejeição de zero checkpoints em `--verify`). Partidas encerradas com `ticks_executed == 0` devem reportar explicitamente `no_verifiable_ticks` em vez de alegar determinismo verificado.

### 5. Resumos de Telemetria por Sessão e Atribuição Honesta de RTT

- **Registro Orientado a Evento (Nunca Amostragem por Tick):** *(Proposta de rascunho)* Cada `Instance` registra uma observação de RTT reportado pelo cliente **apenas** ao processar um `PingIntent` válido com `client_rtt_us > 0` (nunca lendo `last_reported_rtt_us` a cada tick e nunca gravando `0` quando não há medição disponível).
- **Atribuição Honesta:** As métricas de RTT no servidor chamam-se explicitamente `client_reported_rtt_*` (contagem, mín/média/máx µs e média da variação absoluta entre relatórios consecutivos). Como `PingIntent` não carrega ID da medição original, pings consecutivos podem repetir a mesma amostra; portanto, **a série autoritativa de RTT por `Pong` (descontando `server_hold_us`), jitter e perda pertence ao cliente/SDK (Bloco 2)**.
- **Persistência por Sessão e Época (`.sessions.jsonl`):** *(Requisito da spec + proposta de rascunho)* Cada sala grava uma linha JSON por `(session_id, session_epoch)` finalizado em `<prefixo_captura>.sessions.jsonl` em: desconexão explícita, rebind ativo de `SocketAddr` (fechando a época antiga e abrindo a nova), retomada de grace period, expiração de timeout/grace, `MatchState::Ended`, `destroy-room` e shutdown do servidor.
  - **Campos:** chave de correlação `(server_run_id, match_seq, room_id, session_id, session_epoch)`, `entity_id`, `end_reason`, `joined_at_utc_ms`, `ended_at_utc_ms`, `client_reported_rtt_count`, `client_reported_rtt_min_us`, `client_reported_rtt_avg_us`, `client_reported_rtt_max_us`, `client_reported_rtt_mean_abs_delta_us` (todos `null` quando a contagem for `0`), `pongs_sent`, `movement_intents_received`, `stale_movement_dropped`, `duplicate_movement_dropped`.
  - **Separação Estrita:** Zero campos de `access_token` ou `session_token`; excluído de `compute_canonical_state_hash` e do `.loci`; descartes locais observáveis pelo servidor nunca são misturados com perda estimada pelo cliente.
- **Métricas Lock-Free no Console:** `RoomMetrics` (apenas atômicos, atualizados uma vez por tick) e `EdgeMetrics` (atômicos globais do demux) continuam alimentando os comandos `rooms` / `metrics` sem locks nos caminhos quentes de simulação ou rede.

## Consequências

**Positivas:**
- **Captura de Evidências Obrigatória:** Multi-sala grava `.loci` + `.sessions.jsonl` por padrão, e `--playtest` impede salas sem gravação ou abertas, evitando repetir a lacuna da sessão LAN da Fase 6.5.
- **Diagnóstico Individual Honesto:** `.sessions.jsonl` orientado a evento preserva a experiência por jogador/época sem inflar uma única amostra nem vazar tokens, com correlação direta com a telemetria do SDK (Bloco 2).
- **Trabalho Limitado e Coleta Automática:** Orçamento por tick, escopo curto de lock, thread reaper dedicada e reserva atômica de arquivos eliminam drenagem infinita, bloqueios cruzados de rota, salas zumbis em `Ended` e sobrescrita/erros silenciosos de gravação.
- **Zero Novas Dependências e Protocolo Congelado:** `Cargo.toml` e `proto/game_packets.proto` permanecem inalterados.

**Negativas:**
- **Contenção Física no Host Permanece:** Threads dedicadas não isolam núcleos de CPU, escalonador do SO, I/O de disco (incluindo autosaves integrais do `ReplayRecorder`) nem o socket UDP compartilhado; o isolamento físico depende de dimensionamento e medição empírica no host.
- **Custo de Thread de SO:** Cada sala ativa consome uma thread de SO (~8 MB de stack virtual padrão). Adequado até `<= 16` salas; revisitar acima de `32–64` salas simultâneas.
- **Acoplamento em NAT Compartilhado:** Tráfego abusivo de um cliente atrás de NAT/CGNAT compartilhado consome o mesmo bucket dos jogadores legítimos daquele IP.
- **Console Apenas Local:** Não há API remota de admin na Fase 7; `--playtest` exige TTY interativo privado (`tmux`/console local) e recusa emissão de convites com `stdout` não-TTY (`--invite-out` adiado).

## Decisões Resolvidas vs. Medições Empíricas Pendentes

### Decisões Arquiteturais Resolvidas (Aguardando Revisão Arquitetural Final)
1. **Concorrência e Limites:** Uma thread de SO dedicada por sala + demux UDP compartilhado + sem `tokio`; `ROOM_QUEUE_CAPACITY = 1024`, `MAX_PACKETS_PER_TICK = 256` (configurável) e `MAX_FINISHED_HISTORY = 64` (apenas metadados; remoção circular nunca apaga o indicador global persistente de falha).
2. **`JoinIntent` para Sala Inexistente:** Descarte silencioso (`unknown_room_dropped++`), preservando rejeições explícitas em salas existentes (convite inválido / lotação `max_players`) e orientação de conexão no SDK (Bloco 2).
3. **Entrega Exclusiva em TTY Privado:** `--invite-out` adiado; convites emitidos apenas no terminal interativo privado (`--playtest` recusa `stdout` redirecionado/não-TTY), gerados automaticamente a cada `create-room`, nunca gravados em logs/capturas nem exibidos em `rooms`/`metrics`/histórico.
4. **Alinhamento Futuro do Roadmap:** `docs/roadmap.md` e `docs/roadmap.pt-BR.md` serão atualizados em commit separado após aprovação da ADR-0023, priorizando objetivos arquiteturais e delegando a estratégia de concorrência à ADR-0023.

### Medições Empíricas Pendentes (Obrigatórias Antes do Playtest — Não Bloqueiam a Implementação)
Hosts candidatos: **VPS Oracle Cloud Always Free** (SSH + `tmux`) e **servidor doméstico dedicado** (`Intel Core i3-2120`, `8 GB RAM`, local/SSH + `tmux` com port-forwarding UDP temporário no roteador).
- **Distinção de Capacidade:** Separar explicitamente (a) o limite administrativo configurável do engine (`MAX_ROOMS = 16`), (b) a capacidade operacional efetivamente validada em cada host e (c) a carga necessária para o playtest online 3v3. Sustentar `16` salas simultâneas em cada host **não** é condição de aceite da Etapa 2.
1. **Rate Limit em NAT Compartilhado (`300 pps / burst 120 / 4096 IPs`, provisório):** Medir 6 clientes reais da `loci-arena` no mesmo IP (joystick, entrada simultânea, reconexão e opcionalmente 2 salas no mesmo IP) exigindo zero descartes legítimos antes de congelar os valores do playtest.
2. **Contenção Multi-Sala a 30 Hz, Memória, Disco e Autosaves:** Medir intervalo de tick da Sala B, overrun, RSS, crescimento em disco e impacto dos autosaves do `ReplayRecorder` com e sem carga pesada na Sala A no(s) host(s) candidato(s) antes de convidar os alunos.
