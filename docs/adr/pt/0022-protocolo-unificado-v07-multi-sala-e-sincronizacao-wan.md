# ADR 0022: Protocolo Unificado `v0.7` para Roteamento Multi-Sala e Sincronização WAN

## Status

Aceito

## Contexto

A Fase 6.5 foi encerrada com ressalvas documentadas (`v0.6.5-rev.9`), estabelecendo scripting Lua determinístico, templates modulares, documentação de onboarding e filtragem monotônica por sessão para sequências de movimento (`ClientSession::last_movement_sequence_id`). Avançar para a Fase 7 (`v0.7`) exige resolver duas necessidades arquiteturais simultâneas que compartilham o contrato de rede Protobuf (`proto/game_packets.proto`):

1. **Roteamento Multi-Instância de Salas ([ADR-0002](0002-arquitetura-baseada-instancias.md)):**
   - Múltiplas salas `Instance` concorrentes devem compartilhar uma única porta UDP para manter o deploy em VPS e as regras de firewall simples.
   - Os envelopes de entrada `GamePacket` atualmente não carregam identificador de sala, e os pacotes de saída `ServerResponse` não informam o ID resolvido da sala/instância.

2. **Prontidão para Playtest WAN (RTT de 40–120 ms, Jitter e Perda de Pacotes):**
   - A reconciliação de predição no cliente precisa de um ACK autoritativo **específico de movimento** (`ack_movement_sequence_id`) em cada snapshot `WorldState`, para que os clientes descartem apenas inputs de movimento (`MoveIntent` e `MoveToPositionIntent`) realmente consumidos pela simulação — nunca heartbeats (`PingIntent`), ações ou tráfego administrativo.
   - Repetir todas as entradas `StaticObstacleState` dentro de cada snapshot `WorldState` em 30 Hz atingiu `1.430 B` no benchmark isolado com 6 jogadores, ultrapassando um orçamento seguro de `~1.200 B` para MTU UDP na internet e correndo risco de fragmentação IP e amplificação de perda de pacotes em Wi-Fi residencial e redes móveis.
   - Simplesmente omitir obstáculos estáticos exige negociação explícita de capacidades (para que clientes `v0.6` continuem funcionando), detecção de mudanças de versão, chunking UDP limitado e recuperação de perdas guiada pelo cliente.

Evoluir o contrato de rede em duas rodadas separadas com quebras de compatibilidade forçaria atualizações duplicadas em `loci2d`, `sdk-love2d` e `loci-arena`. Em consonância com o [ADR-0004](0004-formato-serializacao-pacotes.md), o [ADR-0005](0005-serializacao-binaria-multilinguagem.md), o [ADR-0010](0010-formato-replay-event-sourcing.md) e o [ADR-0013](0013-navegacao-e-movimentacao-por-destino-autoritativa.md), congelamos um único contrato Protobuf `v0.7` aditivo antes de implementar o `RoomManager` e os recursos WAN do SDK.

## Decisão

Estendemos `proto/game_packets.proto` com um contrato de rede `v0.7` aditivo e retrocompatível apoiado em cinco pilares:

### 1. Compatibilidade Aditiva (`SCHEMA_VERSION = 1` + `JoinIntent.client_capabilities`)
- `SCHEMA_VERSION` permanece `1` para que clientes e SDKs `v0.6` existentes continuem conectando sem atualização imediata.
- `JoinIntent` recebe `uint32 client_capabilities = 4;`.
- O bit `0` (`CAP_VERSIONED_OBSTACLES = 1 << 0`) habilita o cliente a receber snapshots `WorldState` compactos que omitem o array repetido `obstacles` e passam a usar a entrega versionada via `ObstacleSyncChunk`.
- Clientes que conectam com `client_capabilities = 0` (comportamento legado `v0.6`) continuam recebendo `WorldState.obstacles` completo em todo tick.

### 2. Roteamento de Salas em Porta Compartilhada (`GamePacket.room_id` e `ServerResponse.room_id`)
- `GamePacket` recebe `uint64 room_id = 4;`.
  - `room_id = 0` é reservado como alias da sala padrão/lobby para retrocompatibilidade com clientes single-room e ferramentas CLI.
  - Valores diferentes de zero identificam a sala de destino gerenciada pelo futuro `RoomManager`.
- `ServerResponse` recebe `uint64 room_id = 4;`, preenchido com o ID resolvido da instância (`self.id`) nas respostas `"joined"` e `"resumed"` (`0` em erros stateless como incompatibilidade de versão ou sala inexistente).

### 3. ACK de Snapshot Específico de Movimento (`ServerPacket.ack_movement_sequence_id`)
- `ServerPacket` recebe `uint64 ack_movement_sequence_id = 4;` ao lado do `oneof payload` existente (`world_state = 2`, `response = 3`, `obstacle_sync = 5`).
- Garantias do contrato:
  1. Em envelopes `WorldState`, `ack_movement_sequence_id` expõe `ClientSession::last_movement_sequence_id.unwrap_or(0)` cobrindo **tanto** `MoveIntent` quanto `MoveToPositionIntent` ([ADR-0013](0013-navegacao-e-movimentacao-por-destino-autoritativa.md)).
  2. Ele avança mesmo quando uma intenção de movimento é deliberadamente rejeitada pela lógica autoritativa em Lua, garantindo que pacotes atrasados antigos não sejam reaplicados após o fim de um stun/root.
  3. Ele permanece inalterado após `PingIntent`, `ActionIntent`, `ObstacleSyncRequest` ou tráfego administrativo, evitando que contadores independentes de heartbeat (como a sequência `50000+` de `src/bin/client.rs`) descartem inputs de movimento pendentes no cliente.
  4. Ele segue exatamente as mesmas regras de reset por época de conexão que `last_movement_sequence_id`: resetado para `0` em retomada após grace period ou rebind ativo de `SocketAddr`, e preservado em re-join no mesmo endereço.
- Em envelopes que não são snapshots (`ServerResponse` e `ObstacleSyncChunk`), `ack_movement_sequence_id` é definido como `0`.
- Para evitar trabalho redundante de serialização por cliente, o `GameLoop` codifica os bytes de `WorldState` **uma única vez** por variante (`full` para clientes legados, `compact` para clientes com `CAP_VERSIONED_OBSTACLES`) e monta diretamente o `ServerPacket` de cada destinatário com seu `ack_movement_sequence_id` específico via `encode_world_state_server_packet`.

### 4. Sincronização Versionada e em Chunks de Obstáculos Estáticos (`obstacles_version`, `ObstacleSyncRequest`, `ObstacleSyncChunk`)
- `WorldState` recebe `uint32 obstacles_version = 9;` (presente tanto em snapshots completos quanto compactos).
- `Instance::obstacles_version` inicia em `0` e é incrementado via `wrapping_add(1).max(1)` sempre que a geometria estática muda de fato (`add_static_obstacle`, `remove_static_obstacle` quando havia entrada, ou `set_obstacle_property` quando o valor armazenado muda).
- `ClientIntent` recebe `ObstacleSyncRequest obstacle_sync = 7;`:
  ```protobuf
  message ObstacleSyncRequest {
    uint32 expected_version = 1;
    repeated uint32 missing_chunks = 2;
  }
  ```
- `ServerPacket.payload` recebe `ObstacleSyncChunk obstacle_sync = 5;`:
  ```protobuf
  message ObstacleSyncChunk {
    uint32 obstacles_version = 1;
    uint32 chunk_index = 2;
    uint32 chunk_count = 3;
    repeated StaticObstacleState obstacles = 4;
  }
  ```
- **Orçamento de Datagrama e Chunking:** `chunk_static_obstacles` empacota entradas `StaticObstacleState` de forma gulosa para que os datagramas `ServerPacket` codificados permaneçam dentro de `MAX_OBSTACLE_SYNC_DATAGRAM_BYTES = 1200` bytes (com fallback de item único caso um único obstáculo exceda o orçamento, garantindo progresso).
- **Sinal Explícito de Limpeza de Geometria:** Quando a lista de obstáculos está vazia (ex.: todas as paredes dinâmicas foram destruídas em `version > 0`, ou em uma solicitação explícita de sync em `version == 0`), o servidor emite um único chunk explícito `{ obstacles_version, chunk_index: 0, chunk_count: 1, obstacles: [] }` para que os clientes limpem geometria obsoleta com segurança.
- **Recuperação de Perda e Anti-Amplificação:**
  - No join/reconexão com `CAP_VERSIONED_OBSTACLES` (quando `obstacles_version > 0`) e sempre que `session.last_pushed_obstacles_version != instance.obstacles_version`, o servidor envia o conjunto completo de chunks uma vez e atualiza `last_pushed_obstacles_version`.
  - Se um cliente detectar divergência de versão ou perda de chunks, ele envia `ObstacleSyncRequest`.
  - Quando `missing_chunks` está vazio ou `expected_version != current`, o servidor reenvia todos os chunks da versão atual.
  - Quando `missing_chunks` não está vazio para a versão correspondente, os índices são deduplicados com `BTreeSet` (impedindo amplificação UDP por índices repetidos) e índices fora do intervalo são ignorados.

### 5. Isolamento do Replay Canônico e Determinismo
- `ObstacleSyncRequest` é estritamente uma requisição de transporte/sincronização: nunca invoca Lua, nunca avança `last_movement_sequence_id` e nunca é gravada em arquivos de replay `.loci`.
- `obstacles_version`, `client_capabilities`, `last_pushed_obstacles_version` e `ack_movement_sequence_id` são excluídos de `compute_canonical_state_hash`, mantendo bit-exatas as gravações `.loci` existentes verificadas pela suíte de determinismo de replay ([ADR-0010](0010-formato-replay-event-sourcing.md)).

## Consequências

**Positivas:**
- **Única Evolução Coordenada de Protocolo:** Roteamento multi-sala, reconciliação WAN e replicação de obstáculos segura para MTU chegam juntos em um schema aditivo sem quebrar clientes ou replays `v0.6`.
- **Reconciliação Precisa:** `ack_movement_sequence_id` impede o descarte incorreto de inputs de movimento não confirmados quando heartbeats ou ações se intercalam.
- **Segurança de MTU e Resiliência em WAN:** Snapshots `WorldState` compactos eliminam o overhead recorrente de geometria estática, enquanto chunks limitados a `<= 1.200 B` com retry deduplicado se recuperam de forma limpa de perda de pacotes UDP.
- **Baixo Overhead de CPU por Tick:** A pré-codificação compartilhada de `WorldState` evita re-serializar estados idênticos de entidades para cada destinatário.

**Negativas:**
- **Duas Variantes de Snapshot Quando Clientes Mistos Coexistem:** Enquanto clientes legados (`client_capabilities = 0`) e `v0.7` (`CAP_VERSIONED_OBSTACLES`) compartilharem uma partida, o servidor codifica tanto o buffer compacto quanto o completo de `WorldState` naquele tick.
- **Estado de Remontagem no Cliente:** Clientes que optarem por `CAP_VERSIONED_OBSTACLES` precisam armazenar em buffer e remontar frames `ObstacleSyncChunk` por `obstacles_version`, além de disparar requisições de retry em caso de timeout ou divergência.
- **Execução Multi-Sala Adiada:** O roteamento em porta compartilhada (`room_id`) fica definido no protocolo aqui, enquanto a execução concorrente do `RoomManager`, a gravação automática de `.loci` por sala e o rate-limiting UDP de borda para VPS permanecem no próximo passo da Fase 7.
