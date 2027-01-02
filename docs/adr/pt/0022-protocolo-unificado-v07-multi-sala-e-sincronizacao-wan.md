# ADR 0022: Protocolo Unificado `v0.7` para Roteamento Multi-Sala e Sincronização WAN

## Status

Aceito (Revisado em `2026-12-20` após medição empírica da Arena no PR #74)

A [emenda B2-01](#b2-01) e o [plano de correção](../../roadmap-specs/phase7-b2-01-authoritative-entity-id-plan.md) foram aprovados para implementação em `2026-12-25`. O contrato publicado na `v0.7.0` permanece como referência de compatibilidade. A implementação no servidor para a `v0.7.1` será feita em PR separado.

## Contexto

A Fase 6.5 foi encerrada com ressalvas documentadas (`v0.6.5-rev.9`), estabelecendo scripting Lua determinístico, templates modulares, documentação de onboarding e filtragem monotônica por sessão para sequências de movimento (`ClientSession::last_movement_sequence_id`). Avançar para a Fase 7 (`v0.7`) exige resolver três necessidades arquiteturais simultâneas que compartilham o contrato de rede Protobuf (`proto/game_packets.proto`):

1. **Roteamento Multi-Instância de Salas e Isolamento de Época ([ADR-0002](0002-arquitetura-baseada-instancias.md), [ADR-0009](0009-estrategia-autenticacao-simplificada-auto-join.md)):**
   - Múltiplas salas `Instance` concorrentes devem compartilhar uma única porta UDP para manter a hospedagem simples em uma VPS temporária ou máquina auto-hospedada.
   - Os envelopes de entrada `GamePacket` e saída `ServerPacket` precisam identificar tanto o `room_id` resolvido quanto um `session_epoch` não zero, impedindo que pacotes atrasados de uma sala anterior, ID reciclado ou socket antigo corrompam entidades, geometria ou estado de ACK da sessão atual.
   - Playtests efêmeros pela internet exigem criação de salas apenas no servidor com um `JoinIntent.access_token` opcional por sala (conforme a Emenda de `2026-12-20` à [ADR-0009](0009-estrategia-autenticacao-simplificada-auto-join.md)).

2. **Prontidão para Playtest WAN sob Carga Real do `loci-arena` (RTT de 40–120 ms, Jitter e Perda de Pacotes):**
   - A reconciliação de predição no cliente precisa de um ACK autoritativo **específico de movimento** (`ack_movement_sequence_id`) em cada snapshot `WorldState`, descartando apenas inputs de movimento (`MoveIntent` e `MoveToPositionIntent`) consumidos pela simulação — nunca heartbeats (`PingIntent`), ações ou tráfego de sincronização.
   - A medição empírica em dois replays 3v3 da Rodada 2 do `loci-arena` (`mata_mata` e `mata_mata_grande`, 44 propriedades string por jogador) mostrou que apenas omitir obstáculos estáticos ainda gerava pacotes `WorldState` compactos de `5.779–7.039 B` (`1.557/1.557` ticks acima de `1.200 B`). Mais de 96% desses bytes vinham do reenvio de `properties` chave-valor inalteradas 30 vezes por segundo.
   - Em consonância com o [ADR-0016](0016-propriedades-de-entidade-orientadas-a-dados-e-agnosticismo.md), o núcleo Rust deve permanecer totalmente agnóstico a campos de jogo (`hp`, `mana`, `team`, etc.), logo a redução de banda deve ser genérica via tick de modificação por propriedade/global (`last_changed_tick`) combinada com entrega atômica via `WorldStateFragment` `<= 1.200 B` para keyframes e picos raros de combate.
   - Os chunks de obstáculos estáticos devem impor estritamente o limite de `<= 1.200 B` por datagrama UDP (rejeitando explicitamente obstáculos individuais acima do orçamento em vez de estourar o MTU), e a telemetria de RTT deve usar uma troca explícita `PingIntent` → `Pong` em vez de colidir com `WorldState.tick`.

Evoluir o contrato de rede em rodadas separadas com quebras de compatibilidade forçaria atualizações duplicadas em `loci2d`, `sdk-love2d` e `loci-arena`. Em consonância com o [ADR-0005](0005-serializacao-binaria-multilinguagem.md) (que substituiu o [ADR-0004](0004-formato-serializacao-pacotes.md)), o [ADR-0010](0010-formato-replay-event-sourcing.md) e o [ADR-0013](0013-navegacao-e-movimentacao-por-destino-autoritativa.md), congelamos um único contrato Protobuf `v0.7` aditivo antes de implementar o `RoomManager` e os recursos WAN do SDK.

## Decisão

Estendemos `proto/game_packets.proto` com um contrato de rede `v0.7` aditivo e retrocompatível apoiado em sete pilares:

### 1. Negociação Aditiva de Capacidades (`SCHEMA_VERSION = 1` + `JoinIntent.client_capabilities`)
- `SCHEMA_VERSION` permanece `1` para que clientes e SDKs `v0.6` existentes continuem conectando sem atualização imediata.
- `JoinIntent` recebe `uint32 client_capabilities = 4;` e `string access_token = 5;`.
- Bits de capacidade:
  - Bit `0` (`CAP_VERSIONED_OBSTACLES = 1 << 0`): habilita snapshots `WorldState` compactos sem o array repetido `obstacles`, usando entrega versionada via `ObstacleSyncChunk`.
  - Bit `1` (`CAP_DELTA_STATE = 1 << 1`): habilita snapshots `WorldState` delta genéricos baseados em `last_changed_tick` (`is_delta`, `baseline_tick`) e remontagem atômica de `WorldStateFragment` `<= 1.200 B`.
- Clientes que conectam com `client_capabilities = 0` (comportamento legado `v0.6`) continuam recebendo snapshots `WorldState` completos e não fragmentados em todo tick.

### 2. Roteamento Multi-Sala, Isolamento de Época e Acesso Controlado
- `GamePacket` recebe:
  - `uint64 room_id = 4;` (`0` reservado como alias padrão/lobby para retrocompatibilidade).
  - `uint32 session_epoch = 5;` (`0` antes do join ou em clientes legados; ecoado do `ServerResponse` após confirmação).
  - `uint64 ack_snapshot_tick = 6;` (maior tick de snapshot aplicado na `session_epoch` atual; `0` indica ausência de confirmação válida e, isoladamente, preserva uma baseline já estabelecida no servidor — enquanto a baseline no servidor for `0`, ele envia keyframes completos).
  - `bool request_keyframe = 7;` (`true` reinicia explicitamente uma baseline já estabelecida para `0` e avança `ClientSession::keyframe_floor_tick` para o tick atual, impedindo que `ack_snapshot_tick` atrasados pré-reset reativem uma baseline obsoleta).
- `ServerResponse` recebe `uint64 room_id = 4;` e `uint32 session_epoch = 5;`.
- `ServerPacket` recebe `uint64 room_id = 8;` e `uint32 session_epoch = 9;` em todos os envelopes de saída (`WorldState`, `WorldStateFragment`, `ServerResponse`, `ObstacleSyncChunk`, `Pong`).
- **Validação de Época e Sala:** Um alocador atômico global de `u32` não zero garante épocas distintas entre novos joins, retomadas de grace period, rebinds ativos de `SocketAddr` e instâncias com `room_id` reciclado (re-joins ativos no mesmo endereço preservam `session_epoch` e `last_movement_sequence_id`, mas resetam `last_acked_snapshot_tick` para `0`). Pacotes não-handshake devem passar pela validação de `(room_id, session_epoch)` **antes** de atualizar atividade da sessão (`last_seen`), ACKs, simulação Lua ou replay: `room_id` deve ser `0` ou coincidir com o ID da instância ativa, e sessões `v0.7` estabelecidas (`client_capabilities != 0 || seen_nonzero_epoch`) rejeitam `session_epoch == 0` bem como qualquer época divergente (preservando clientes legados com `client_capabilities == 0`). Servidor e clientes `v0.7` descartam envelopes incompatíveis.
- **Acesso Controlado ([Emenda ADR-0009](0009-estrategia-autenticacao-simplificada-auto-join.md)):** Quando uma `Instance` possui `access_token` configurado no servidor (não vazio após trim; `--access-token` e `--generate-access-token` rejeitam valores vazios/espaços e combinações conflitantes), `JoinIntent.access_token` é validado em tempo constante (salvo retomada válida por `session_token`) **antes** de alocar entidade ou sessão.

<a id="b2-01"></a>

#### Emenda de 2026-12-25 — B2-01 · Identificação autoritativa do jogador local

O servidor já vincula cada sessão admitida a uma entidade conforme a [ADR-0008](0008-ciclo-de-vida-sessao-e-identidade-cliente.md). Dois clientes chamados `player_A` receberam entidades distintas na `v0.7.0`, mas as duas instâncias do SDK `v0.6.9` selecionaram a primeira entidade com esse nome. Nomes podem se repetir, mudar ou ser omitidos em deltas. Exigir nomes exclusivos imporia uma regra de jogo. Incluir o ID do destinatário em cada snapshot complicaria a codificação compartilhada. Adotamos a **opção C**, que comunica o vínculo existente durante o handshake.

**Decisão de protocolo.** Acrescentar `uint64 entity_id = 6;` apenas a `ServerResponse`. Toda resposta bem-sucedida `joined` ou `resumed` traz o valor não zero de `JoinResult::entity_id()`, inclusive para clientes que anunciam zero capacidades. Todas as demais respostas usam zero, inclusive erros vinculados à sessão. O Proto3 pode omitir o zero na serialização. Preservar os campos 1–5, `SCHEMA_VERSION = 1`, as capacidades, o envelope e o [handshake da ADR-0009](0009-estrategia-autenticacao-simplificada-auto-join.md). Conhecer o ID não autoriza o envio de comandos em nome da entidade. O servidor continua identificando o remetente pela sessão. Simulação, hashes canônicos e replays v1/v2 permanecem inalterados.

**Escopo e duração.** Interpretar o ID no contexto da conexão atual, da sala resolvida e da época da sessão. O rejoin ativo no mesmo endereço preserva entidade e época. A retomada durante a carência e o rebind ativo preservam a entidade e alocam uma nova época. Uma nova admissão após a expiração aloca nova entidade e nova época. Uma sala reciclada pode reutilizar um ID numérico. Nunca inferir o vínculo pelo token, pela ordem de chegada, pelo ACK de movimento ou pela ordem numérica dos IDs. Tratar o token de sessão como opaco.

**R-01 · Opção B — Validar por categoria de resposta.** Preservar os [escopos de rejeição do RoomManager](../../../src/game_loop/tick.rs#L607-L632) da `v0.7.0`. O cliente verifica o remetente, a estrutura da resposta e a concordância entre envelope e resposta quanto à sequência, sala e época. Classificar por status e escopo antes de alterar credenciais, identidade, tentativas pendentes, watchdog ou RTT e antes de emitir callbacks. Usar marcadores protocolares como `rejected:` e tratar o motivo como texto de apresentação. Essas regras dispensam outro campo no protocolo.

| Resposta moderna | Validação e efeito permitido |
|---|---|
| `joined` / `resumed` | Exigir tentativa de join vigente e sua sequência, token não vazio, época não zero e a sala solicitada. O alias `0` resolve para uma sala não zero. Aplicar a política de identidade abaixo antes de confirmar o vínculo. |
| Rejeição `Unbound` | Exigir `rejected:`, sequência do join vigente, sala e época `0/0`, ID de entidade zero e token vazio. Mesmo para uma sala explícita, informar o resultado e encerrar apenas essa tentativa. Preservar eventual sessão ativa e seu watchdog. |
| Rejeição `SessionBound` ou erro assíncrono de sessão | Exigir sala e época da sessão ativa, ID de entidade zero e token vazio. Encaminhar ao tratamento da sessão. A sequência de um erro pode ser um tick. A coincidência numérica não confirma nem cancela um join. |

Descartar respostas inválidas, alheias ou superadas sem efeitos. Distinguir cada retransmissão, inclusive quando o socket for reutilizado. Sala inexistente, alias sem sala padrão ou época obsoleta em pacote de jogo continuam resultando em descarte silencioso. O timeout por si só não identifica a causa. Selecionar o tratamento legado explicitamente, nunca apenas por receber `0/0`.

**R-02 · Opção B — Reconexão pela finalidade da tentativa.** O SDK preserva a finalidade entre retransmissões. Uma entrada inicial nunca emite `on_reconnected(entity_id)`, mesmo que a perda de `joined` leve a um [rejoin no mesmo endereço](../../../src/world/instance.rs#L1358-L1387) com `resumed`. Uma retomada explícita por `resume` ou `connect` com token só emite o callback após confirmar a continuidade da sessão solicitada. Na recuperação automática após a perda de uma conexão utilizável, o callback indica que a conexão voltou a ser utilizável, inclusive se houve nova admissão após expiração. Nesse caso, descartar o estado da sessão anterior.

Aplicar o R-01 antes de avaliar a continuidade. Na `v0.7.0`, comparar o token opaco retornado com o original no contexto do servidor e da sala e verificar o ID anterior quando conhecido. O status `resumed` isolado não prova continuidade. Preservar a ADR-0003 do SDK, consumindo o evento uma única vez antes de chamar o código do jogo e somente quando `get_my_entity()` já devolver o `PLAYER` atualizado. Ver [regras e casos de aceite do R-02](../../roadmap-specs/phase7-b2-01-authoritative-entity-id-plan.md#r-02).

**R-03 · Opção B — Sessão confirmada e disponibilidade do jogador.** O SDK representa o ciclo de vida da conexão por quatro estados internos, independentes da finalidade definida no R-02. Ao iniciar uma tentativa, passa de `DISCONNECTED` para `JOIN_PENDING`. Um sucesso validado pelo R-01 encerra as retransmissões de `JoinIntent` e leva a `AWAITING_STATE`. A sessão já mantém heartbeat e watchdog. Até aplicar atomicamente um estado válido que contenha o `PLAYER` confirmado, `get_my_entity()` retorna `nil` e a predição e os comandos de jogo ficam suspensos. Só então o SDK entra em `READY` e pode emitir o callback previsto no R-02.

O prazo de sincronização é independente do watchdog de transporte. Receber `Pong` não prolonga esse prazo. Com `CAP_DELTA_STATE`, seguir a cadência e os limites da §4, confirmar somente estados aplicados e solicitar `request_keyframe` de forma limitada quando faltar a baseline de um delta. Impedir regressão de tick no mesmo vínculo, inclusive para o tick zero. Se o jogador desaparecer de um estado válido, voltar a `AWAITING_STATE` e preservar a identidade enquanto a sessão for válida. Recuperar o jogador nessa mesma sessão, por si só, não gera outro `on_reconnected`. O [plano do R-03](../../roadmap-specs/phase7-b2-01-authoritative-entity-id-plan.md#r-03) detalha as transições e a saída em caso de falha persistente. Nenhuma mensagem adicional é necessária.

**Compatibilidade.** O modo WAN estrito exige o servidor `v0.7.1` ou posterior que implemente este contrato. ID ausente ou zero em sucesso correlacionado indica incompatibilidade explícita. Somente o modo legado habilitado explicitamente admite identificação pelo nome exato em estado completo com um único `PLAYER` correspondente. Em caso de ambiguidade, falhar sem escolher um jogador. O ID autoritativo sempre prevalece. Leitores antigos podem ignorar o campo 6 e manter o comportamento anterior.

O [plano de correção do B2-01](../../roadmap-specs/phase7-b2-01-authoritative-entity-id-plan.md) detalha validação, publicação e divisão do trabalho entre servidor e SDK.

### 3. ACK de Snapshot Específico de Movimento (`ServerPacket.ack_movement_sequence_id`)
- `ServerPacket` expõe `uint64 ack_movement_sequence_id = 4;` ao lado do `oneof payload` (`world_state = 2`, `response = 3`, `obstacle_sync = 5`, `world_state_fragment = 6`, `pong = 7`).
- Garantias do contrato:
  1. Em envelopes `WorldState` e `WorldStateFragment`, `ack_movement_sequence_id` expõe `ClientSession::last_movement_sequence_id.unwrap_or(0)` cobrindo **tanto** `MoveIntent` quanto `MoveToPositionIntent` ([ADR-0013](0013-navegacao-e-movimentacao-por-destino-autoritativa.md)).
  2. Ele avança mesmo quando uma intenção de movimento é deliberadamente rejeitada pela lógica autoritativa em Lua, garantindo que pacotes atrasados antigos não sejam reaplicados após o fim de um stun/root.
  3. Ele permanece inalterado após `PingIntent`, `ActionIntent`, `ObstacleSyncRequest` ou tráfego administrativo, evitando que contadores independentes de heartbeat (como a sequência `50000+` de `src/bin/client.rs`) descartem inputs de movimento pendentes no cliente.
  4. Ele segue exatamente as mesmas regras de reset por época de conexão que `last_movement_sequence_id`: resetado para `0` em retomada após grace period ou rebind ativo de `SocketAddr`, e preservado em re-join no mesmo endereço.
- Em envelopes que não são snapshots (`ServerResponse`, `ObstacleSyncChunk`, `Pong`), `ack_movement_sequence_id` é definido como `0`.

### 4. Snapshots Delta Genéricos e Fragmentação Atômica `<= 1.200 B` (`CAP_DELTA_STATE`)
- **Rastreamento Agnóstico de Mudanças ([ADR-0016](0016-propriedades-de-entidade-orientadas-a-dados-e-agnosticismo.md)):** `Entity` mantém `name_changed_tick` e `property_changed_tick: BTreeMap<String, u64>`, e `Instance` mantém `global_changed_tick: BTreeMap<String, u64>`. Os helpers só gravam `active_tick` quando o valor armazenado realmente muda.
- **Geração Auto-Recuperável de Deltas:** `WorldState` recebe `bool is_delta = 10;` e `uint64 baseline_tick = 11;`. Quando `CAP_DELTA_STATE` está ativo e `0 < baseline_tick < tick`, `Instance::create_delta_snapshot` envia todas as entidades ativas (`id`, `position`, `velocity`, `entity_type`, `radius_bits`) mais apenas nomes, propriedades de entidade e globais com `changed_tick > baseline_tick`. Se um pacote delta for perdido, `ack_snapshot_tick` não avança e o próximo tick reenvia automaticamente tudo o que mudou desde `baseline_tick`, sem exigir ring buffer de histórico no servidor.
- **Cache por Variante e Framing:** `GameLoop` codifica `WorldState` uma única vez por combinação `(include_obstacles, baseline_tick)` necessária naquele tick e monta o envelope de cada sessão (`encode_world_state_server_packet`).
- **Fragmentação Atômica e Limite Estrito:** Quando um `ServerPacket { WorldState }` para cliente `CAP_DELTA_STATE` excede `MAX_UDP_DATAGRAM_BYTES = 1200` (ex.: keyframe inicial ou pico raro de combate), `encode_or_fragment_world_state_packets` fatia os bytes serializados de `WorldState` em datagramas `WorldStateFragment { tick, fragment_index, fragment_count, payload }` estritamente `<= 1.200 B`. Servidor e cliente impõem `MAX_WORLD_STATE_FRAGMENTS = 64` (`MAX_LOGICAL_WORLD_STATE_BYTES = 72.192 B`); snapshots acima do limite são rejeitados explicitamente sem truncamento. O cliente limita a memória de remontagem (no máximo 2 ticks pendentes), nunca mistura ticks diferentes, aplica o snapshot decodificado atomicamente e envia `GamePacket.request_keyframe = true` se receber um delta sem baseline local válida.
- **Cadência Mínima de ACK em WAN:** Para manter `baseline_tick` recente e preservar o encaixe em datagrama único em links WAN reais, clientes/SDKs com `CAP_DELTA_STATE` devem emitir ACKs periódicos de snapshot (`ack_snapshot_tick` via `PingIntent` ou heartbeat ocioso) ao menos a cada `<= 150–200 ms`, mesmo sem movimentação ou ação do jogador.

### 5. Sincronização Versionada e em Chunks de Obstáculos Estáticos (`obstacles_version`, `ObstacleSyncRequest`, `ObstacleSyncChunk`)
- `WorldState` recebe `uint32 obstacles_version = 9;` (presente tanto em snapshots completos quanto delta).
- `Instance::obstacles_version` inicia em `0` e é incrementado via `wrapping_add(1).max(1)` sempre que a geometria estática muda (`try_add_static_obstacle`, `remove_static_obstacle` quando havia entrada, ou `try_set_obstacle_property` quando o valor armazenado muda).
- `ClientIntent` recebe `ObstacleSyncRequest obstacle_sync = 7;` e `ServerPacket.payload` recebe `ObstacleSyncChunk obstacle_sync = 5;`.
- **Orçamento Estrito de Datagrama (R7):** `validate_single_obstacle_budget` e `chunk_static_obstacles` garantem que cada `StaticObstacleState` individual e cada `ServerPacket { ObstacleSyncChunk }` codificado permaneçam estritamente dentro de `MAX_OBSTACLE_SYNC_DATAGRAM_BYTES = 1200` bytes. Obstáculos ou atualizações de propriedade individuais acima desse limite são rejeitados explicitamente sem mutar estado nem incrementar `obstacles_version` (sem fallback acima do orçamento nem truncamento silencioso).
- **Sinal Explícito de Limpeza de Geometria:** Quando a lista de obstáculos está vazia, o servidor emite um único chunk explícito `{ obstacles_version, chunk_index: 0, chunk_count: 1, obstacles: [] }`.
- **Recuperação de Perda, Anti-Amplificação e Monotonicidade:**
  - `ObstacleSyncRequest` só é processado para sessões ativas com `CAP_VERSIONED_OBSTACLES`.
  - Quando `missing_chunks` está vazio ou `expected_version != current`, o servidor reenvia todos os chunks da versão atual e atualiza `last_pushed_obstacles_version`.
  - Pedidos parciais/inválidos com `missing_chunks` deduplicam índices via `BTreeSet`, ignoram índices fora do intervalo e **não** marcam `last_pushed_obstacles_version` como enviado (preservando envios automáticos integrais pendentes).
  - Clientes aplicam comparação modular (`is_u32_version_newer`, com suporte a wrap `u32::MAX -> 1`) para que chunks atrasados antigos nunca sobrescrevam geometria mais nova nem interrompam uma montagem em andamento.

### 6. Correlação Explícita de RTT (`PingIntent` → `Pong`)
- `PingIntent` recebe `uint32 client_rtt_us = 1;` para que clientes informem ao servidor o último RTT de transporte medido em microssegundos (`ClientSession::last_reported_rtt_us`).
- `ServerPacket.payload` recebe `Pong pong = 7;` (`client_sequence_id = 1`, `client_timestamp = 2`, `server_tick = 3`, `server_hold_us = 4`).
- Sessões ativas que enviam `PingIntent` recebem um `Pong` correlacionado ecoando `GamePacket.sequence_id`, `GamePacket.timestamp`, o último tick simulado pelo servidor e `server_hold_us` (microssegundos entre o recebimento UDP e a emissão do `Pong`).
- Clientes devem medir RTT exclusivamente por `Pong.client_sequence_id` (ou `ServerResponse.sequence_id` no join/rejeição), subtraindo `server_hold_us` para isolar o RTT de transporte da espera do tick no servidor, e nunca casando `WorldState.tick` (`ServerPacket.sequence_id`) com sequências de intents enviados.

### 7. Isolamento do Replay Canônico e Determinismo
- `ObstacleSyncRequest`, `PingIntent`, `Pong`, `session_epoch`, `ack_snapshot_tick`, `request_keyframe`, `name_changed_tick`, `property_changed_tick`, `global_changed_tick`, `obstacles_version`, `client_capabilities`, `last_pushed_obstacles_version` e `ack_movement_sequence_id` são excluídos de `compute_canonical_state_hash` e dos arquivos `.loci`, mantendo bit-exatas as gravações verificadas pela suíte de determinismo ([ADR-0010](0010-formato-replay-event-sourcing.md)).
- Antes de gravar `JoinIntent` no registro `ReplayIntentEntry` do `.loci`, `access_token`, `session_token` e `client_capabilities` são removidos (preservando `player_name` para replay determinístico), e segredos de `--access-token` / `--generate-access-token` nunca são gravados em `--log-file`.

## Consequências

**Positivas:**
- **Adequação Real ao `loci-arena` em WAN:** Nos `1.557` ticks medidos de combate 3v3 com 6 jogadores (`681` + `876` ticks em `mata_mata` / `mata_mata_grande`, delta máximo em regime de `1.198 B <= 1.200 B`), deltas genéricos por `last_changed_tick` atingem `99,55%` em 1 datagrama com atraso de 1 tick de ACK, `98,97%` com 3 ticks, `98,39%` com 6 ticks e `83,69%` com ACK periódico a cada 60 ticks — mantendo keyframes e picos raros estritamente `<= 1.200 B` via `WorldStateFragment` atômico, sem nenhuma lógica específica de jogo no Rust.
- **Segurança de Sessão e Sala:** O isolamento por `(room_id, session_epoch)` elimina corrupção de ACK/estado entre salas e épocas, e `JoinIntent.access_token` viabiliza playtests controlados na internet sem antecipar a infraestrutura da Fase 8.
- **Integridade de MTU e RTT:** A rejeição explícita de obstáculos individuais `> 1.200 B` elimina contradições de orçamento, e `Pong` elimina amostras falsas de RTT.

**Negativas:**
- **Codificação por Variante:** Quando clientes ativos possuem combinações distintas de `(include_obstacles, baseline_tick)`, o servidor codifica um buffer `WorldState` por variante distinta naquele tick.
- **Estado de Remontagem e Cache no Cliente:** Clientes com `CAP_VERSIONED_OBSTACLES | CAP_DELTA_STATE` mantêm cache local de entidades/globais, buffer limitado de `WorldStateFragment` e remontagem monotônica de `ObstacleSyncChunk` com retries limitados.
- **Execução Multi-Sala Adiada:** O `RoomManager` concorrente, gravação automática de `.loci` por sala e rate-limiting UDP de borda permanecem no Passo 2 da Fase 7.

## Emenda — Modo Nível 1 Full Snapshot de Primeira Classe (`#103`)
`JoinIntent.client_capabilities = 0` é oficialmente suportado como **Nível 1 (Full Snapshot)** na escada progressiva de sincronização em 3 níveis (`0`: Full Snapshot, `1`: Obstáculos Versionados, `3`: WAN Completo com delta e fragmentação) — e não apenas como compatibilidade legada `v0.6`. Clientes Nível 1 preservam todas as garantias de sessão `v0.7` (`room_id`, `session_epoch`, `entity_id` autoritativo, `ack_movement_sequence_id` e RTT via `Pong`) e podem conviver na mesma sala com clientes Nível 3. Veja [`docs/guides/custom-client-protocol.pt-BR.md`](../../guides/custom-client-protocol.pt-BR.md).
