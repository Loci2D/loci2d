# ADR 0024: Eventos Determinísticos do Engine em Replays (`ReplayHeader.version = 2` e `StopMovement`)

## Status

Aceita (Fase 7 — `2026-12-21`)

Estende a [ADR-0010](0010-formato-replay-event-sourcing.md) (que permanece Aceita). Apoiada nas ADRs [0005](0005-serializacao-binaria-multilinguagem.md), [0007](0007-simulacao-deterministica-e-ponto-fixo.md), [0008](0008-ciclo-de-vida-sessao-e-identidade-cliente.md), [0011](0011-transmissao-espectador-replay-autoritativo.md), [0013](0013-navegacao-e-movimentacao-por-destino-autoritativa.md), [0014](0014-scripting-embutido-lua-e-command-buffer.md), [0017](0017-maquina-de-estados-do-ciclo-de-vida-e-timers-deterministicos.md) e [0022](0022-protocolo-unificado-v07-multi-sala-e-sincronizacao-wan.md). Funciona em sala única e pode ser integrada antes do `RoomManager` (contexto da ADR-0023).

## Contexto

Pela [ADR-0010](0010-formato-replay-event-sourcing.md), arquivos `.loci` registram intenções discretas de clientes (`Join`, `Move`, `MoveToPos`, `Action`, `Disconnect`) carimbadas por `entity_id` em cada tick. Embora `sweep_timeouts_for_loop()` em `src/world/instance.rs` já emita um `DisconnectIntent` sintético quando a sessão expira (`grace_period_secs == 0` ou fim da carência), a entrada em carência não zero (`grace_period_secs > 0`, padrão `30 s`) em `Instance::check_timeouts()` altera o estado canônico da entidade **sem** gravar nenhum evento no replay:

1. `entity.velocity` é zerada (`DeterministicVector2::ZERO`).
2. `entity.navigation` (quando `Some`) é limpa via `nav.clear()` (`src/world/physics/navigation.rs`).

O hash canônico inclui a velocidade e a navegação (`src/replay/hash.rs`). Se a reprodução omitir a parada, a entidade pode continuar se movendo enquanto sua contraparte ao vivo já parou. Uma desconexão posterior pode remover a entidade das duas simulações antes do próximo checkpoint periódico. Nesse caso, os hashes podem voltar a coincidir apesar da divergência anterior.

### Relação com a ADR-0010

- A [ADR-0010](0010-formato-replay-event-sourcing.md) preserva a decisão original e o schema Protobuf histórico da `v1`. As duas versões do documento agora remetem a esta extensão.
- Permanecem intactos Event Sourcing, `random_seed` e scripts iniciais, associação por `entity_id`, independência de sockets, simulação sequencial e checkpoints SHA-256 canônicos.
- Esta ADR **não** promete compatibilidade arbitrária entre versões distintas de física, scripts Lua ou runtime.

## Decisão

Adotamos a **Opção C: Eventos Internos Determinísticos do Engine na Sequência do Replay**, introduzindo `ReplayHeader.version = 2` com `EngineEvent` em `ReplayIntentEntry` e `StopMovement` como primeiro evento do engine.

### 1. Operação Única `StopMovement` e Regras de Emissão

- **Função Compartilhada em Rust (`apply_stop_movement`):** Tanto `Instance::check_timeouts()` ao vivo quanto `Instance::apply_replay_entry()` no replay executam exatamente a mesma operação Rust sobre `entity_id`:
  - Define `entity.velocity = DeterministicVector2::ZERO`.
  - Se `entity.navigation` for `Some(ref mut nav)`, chama `nav.clear()`.
- **Condição Exata de Emissão:** Ao vivo, em `check_timeouts()`, quando uma sessão ativa entra em `SessionState::GracePeriod` (`grace_period_secs > 0`), `StopMovement` é emitido **somente se** a entidade existir e possuir estado canônico de movimento ativo (`entity.velocity != DeterministicVector2::ZERO` ou `entity.navigation.as_ref().is_some_and(|n| n.target.is_some() || !n.waypoints.is_empty() || n.current_waypoint_index != 0)`).
  - Emitido **uma única vez** por transição aplicável, no tick exato em que ocorreu — **mesmo em ticks sem inputs de cliente**.
  - Entidades paradas, rebind ativo de `SocketAddr`, re-join no mesmo endereço sem mudança de época e timeout com `grace_period_secs == 0` (que já emite `Disconnect`) **não** devem emitir `StopMovement`.
- **Estado Preservado e Limites de Efeitos Colaterais:**
  - Preserva existência da entidade, `position`, `properties`, colisores, `active_timers` e `globals`.
  - Preserva `next_entity_id` e `next_obstacle_id`. Em `Instance::apply_replay_entry`, retornar logo após o sucesso do helper compartilhado `apply_stop_movement`, antes de qualquer ajuste de IDs das intenções de cliente (F-04).
  - **Não** invoca callbacks Lua (`on_move_intent`, `on_nav_intent`, `on_player_leave`).
  - **Não** congela ticks futuros ([ADR-0017](0017-maquina-de-estados-do-ciclo-de-vida-e-timers-deterministicos.md)) e **não** restaura a velocidade anterior na retomada por `session_token`.
  - A expiração efetiva continua disparando `Disconnect` e `on_player_leave` uma vez, como hoje.

### 2. Ordem Exata do Loop Autoritativo e Reprodução

Em todo tick ao vivo em `GameLoop::start` (`src/game_loop/tick.rs`):
1. Aplicar intenções de clientes na ordem processada (preservando intenções rejeitadas por Lua que possam alterar a VM, conforme PR #63).
2. Executar `sweep_timeouts_for_loop()`, emitindo `StopMovement` e/ou `Disconnect` na ordem determinística real de aplicação (inclusive quando várias entidades entram em carência e outras expiram no mesmo tick).
3. Executar `instance.tick_without_timeouts(tick_count)` (`src/world/simulation.rs`).
4. **Confirmar apenas após sucesso (alinhado ao PR #75):** Gravar `tick_entries` no `ReplayRecorder` e avançar `completed_tick` **somente depois** que `tick_without_timeouts` concluir sem erro; erro fatal Lua aborta sem certificar estado parcialmente mutado.

Na reprodução (`ReplayPlayer` em `--verify`, `--export-csv` e `--broadcast`):
- Consumir as entradas de cada tick na ordem gravada (preservando frames legados repetidos no mesmo tick).
- Avançar o mundo via `instance.tick_without_timeouts(tick)`, **sem** reavaliar relógio real, sessões ou timeout da partida.
- A limpeza de inatividade de espectadores em `ReplayPlayer::broadcast_live` permanece independente da simulação reproduzida.

#### Um instante monotônico por varredura de timeouts ao vivo (F-03, opção B)

Após processar as entradas do tick, cada sala consulta o relógio monotônico uma única vez no início da varredura de timeouts. Usar o mesmo instante para avaliar a inatividade de todas as sessões, definir cada novo `entered_at` e verificar todas as expirações de carência. O prazo é atingido quando o tempo decorrido é igual ou superior à duração configurada.

Uma sessão que entra em carência positiva não pode expirar **por tempo decorrido** na mesma varredura. Outras sessões podem expirar nessa varredura. Preservar a desconexão imediata com carência zero e a limpeza independente quando a entidade já não existe.

Os prazos de sessão continuam baseados em tempo decorrido. O replay registra apenas as operações resultantes e sua ordem de aplicação. O instante consultado fica fora do arquivo e do hash canônico.

#### Validação dos scripts antes da reprodução (F-01, opção C)

Aplicar a regra de versionamento de scripts da ADR-0010 §2 à verificação, à exportação CSV e à transmissão para espectadores, inclusive nas APIs Rust, em v1 e v2. Antes do tick 0, conferir tanto a gravação quanto a origem do script usado na execução.

1. Sempre que `header.script_payload` contiver dados, calcular o SHA-256 dos bytes exatamente como foram armazenados e exigir correspondência com `header.script_hash`, mesmo ao usar um script local ou uma instância preparada. Uma cópia local correta não pode encobrir uma gravação inconsistente.
2. Conferir separadamente o script selecionado com o mesmo hash, usando a representação em bytes do gravador. Se a origem local selecionada falhar ou divergir, interromper a reprodução mesmo que a cópia embutida seja válida. Uma gravação v1 legada com apenas o hash do script pode usar um script local ou uma instância preparada correspondente. Se o script exigido estiver indisponível, falhar. O hash vazio só é válido quando não há conteúdo embutido nem script em execução.
3. Nas instâncias preparadas pelo leitor, validar os bytes antes de carregar o Lua. Executar apenas a origem selecionada e chamar `on_init` uma vez por instância. Nas instâncias já preparadas pelo chamador, exigir `instance.script_hash == header.script_hash` mesmo quando um dos valores estiver vazio. Preservar a configuração e nunca inicializar a instância pela segunda vez.

Informar explicitamente a ausência de script obrigatório, as incompatibilidades e as falhas de inicialização do Lua. A CLI encerra com código 1 antes de produzir resultados da reprodução. Essas verificações comprovam a consistência com o cabeçalho gravado. A autoria do arquivo permanece sem autenticação.

**Contenção da descoberta local e `--embedded-only` (R-01).** Na descoberta automática local (`LocalDirOrEmbedded`), `header.map_name` é tratado estritamente como identificador lógico relativo contido sob a raiz de scripts configurada (`dir`). Nomes relativos simples e aninhados são aceitos; strings vazias, `.`, prefixos de unidade/raiz, caminhos absolutos, componentes `..` e links simbólicos que resolvam para fora da raiz (verificados por componentes do caminho canônico) são inelegíveis para descoberta automática sem rejeitar os metadados do arquivo em `from_bytes`. A ausência de candidato local elegível recorre ao payload embarcado (quando presente), enquanto erros de acesso (como `PermissionDenied`) na raiz ou em uma entrada local elegível falham explicitamente sem fallback. A CLI expõe `--embedded-only` para selecionar `ReplayScriptSelection::Embedded` diretamente em `--verify`, `--export-csv` e `--broadcast` (em v1 e v2): ignora `SCRIPT_PATH` e `SCRIPTS_DIR` (inclusive valores do `.env`), exige `--replay`, rejeita conflitos de linha de comando com `--script-path` ou `--scripts-dir` em qualquer ordem antes de reproduzir ou criar saídas, e rejeita replays v1 legados que contenham apenas `script_hash` com payload vazio.

#### Falhas de execução durante a reprodução

Os três consumidores devem interromper a reprodução na primeira falha fatal ao aplicar uma entrada ou avançar a simulação. Retornar um erro de execução com o tick e, em falhas de entrada, o índice da entrada e o ID da entidade. A CLI deve encerrar com código 1 mesmo que o hash canônico coincida. Nenhum consumidor pode anunciar sucesso. Omitir o tick com falha do CSV e dos snapshots para espectadores.

Uma rejeição pelas regras do jogo (`Rejected`) faz parte da execução gravada. Executar o callback uma vez, preservar os efeitos na VM e continuar. Distinguir falhas de execução de arquivos inválidos, ausência de checkpoints e divergências de hash canônico (`DesyncReport`).

#### Separação dos erros de gravação e reprodução (F-02, opção C)

Expor dois tipos públicos de erro em `loci2d::replay`. `ReplayRecordError` distingue entradas inválidas, falhas de codificação e erros de E/S da captura para que o loop autoritativo possa informar a falha da gravação. `ReplayError` distingue falhas de entrada e saída, erros de decodificação e formato, verificação indisponível, falhas de script e de simulação e divergência de estado canônico. Preservar a causa original e, quando aplicável, o contexto do tick e da entrada.

Reservar `DesyncReport` e o marcador `Desync Tick:` da CLI exclusivamente para uma divergência entre um checkpoint gravado e o estado canônico calculado. Um replay válido sem checkpoints continua disponível para reprodução e exportação. A verificação deve falhar com a mensagem `no checkpoints`. Cada comando de reprodução que falhar encerra com código 1.

Essa decisão altera a API Rust anterior à versão 1.0. Não exige novas dependências nem mudanças no protocolo de rede ou no formato do replay.

### 3. Alternativas Descartadas

| Alternativa | Motivo da Rejeição |
|---|---|
| **Movimento neutro sintético `MoveIntent(0, 0)` via Lua** | Invoca `on_move_intent` (que Lua pode rejeitar ou usar para efeitos colaterais), não limpa `NavigationComponent` sem cooperação Lua e mistura input de jogador com ciclo de vida do engine. |
| **Inferência por inatividade a partir dos ticks** | `CLIENT_TIMEOUT_SECS` depende de relógio real e tráfego não canônico (`PingIntent`, `ObstacleSyncRequest`) renova `last_seen` sem gerar entrada no replay ([ADR-0022](0022-protocolo-unificado-v07-multi-sala-e-sincronizacao-wan.md)). |
| **Patches crus de estado canônico** | Quebra o Event Sourcing da [ADR-0010](0010-formato-replay-event-sourcing.md), infla o `.loci` e mascara bugs de simulação em vez de reexecutar a operação autoritativa. |
| **Mudar a regra ao vivo de parada na carência** | Deixar jogadores em carência deslizando por até 30 s prejudicaria a justiça da partida WAN ao vivo. |

### 4. Exclusão de Dados Não Canônicos e Independência da Rede

- `StopMovement` **não** carrega `session_token`, `access_token`, `SocketAddr`, `session_epoch`, `client_rtt_us`, heartbeats nem timestamps de relógio real.
- `compute_canonical_state_hash` (`src/replay/hash.rs`) permanece **inalterado**.
- `proto/game_packets.proto`, `SCHEMA_VERSION = 1` da rede `v0.7` e os SDKs de cliente permanecem **intactos**.

### 5. Contrato de Armazenamento (`proto/replay.proto`, `ReplayHeader.version = 2`)

Novas gravações usam `ReplayHeader.version = 2`, mantendo `magic = "LOCI_REPLAY"` e todos os números de tags existentes. `ReplayTickFrame.entries = 2` permanece uma única lista ordenada, mantendo `ClientIntent intent = 3` e acrescentando `EngineEvent engine_event = 4` em `ReplayIntentEntry` (sem renomeações gratuitas nos tipos gerados pelo Prost):

```protobuf
message StopMovementEvent {}

message EngineEvent {
  oneof event {
    StopMovementEvent stop_movement = 1;
  }
}

message ReplayIntentEntry {
  uint64 entity_id = 1;
  string player_name = 2;
  ClientIntent intent = 3;
  EngineEvent engine_event = 4; // Adicionado em ReplayHeader.version = 2
}
```

**Nome do jogador em `StopMovement` (F-07).** O gravador define `player_name` como `String::new()` para que o Proto3 omita o campo. O leitor identifica o alvo apenas por `entity_id` e ignora qualquer nome informado nesse evento. O comportamento de `Disconnect` permanece inalterado.

**Impacto na API do Prost:** Adicionar `engine_event = 4` gera `pub engine_event: Option<EngineEvent>` em `ReplayIntentEntry`. Testes e helpers em Rust que constroem `ReplayIntentEntry` diretamente apenas adicionam `engine_event: None`.

### 6. Validação na Leitura, Limite de Campos Desconhecidos e Evolução de Versão

#### Ordem de validação e diagnóstico por entrada (F-04)

`ReplayPlayer::from_bytes` (também usado por `load_from_file`) decodifica com Prost (`ReplayError::Decode`), verifica o cabeçalho, a assinatura `LOCI_REPLAY` e a versão, depois valida a estrutura de todas as entradas do arquivo. Violações de cabeçalho ou de estrutura geram `ReplayError::Format`. Só após essa etapa a verificação pode rejeitar a ausência de checkpoints (`Unverifiable`, PR #75). Tanto a CLI quanto as APIs Rust fazem essa checagem antes de preparar ou validar scripts (F-01). Reprodução e exportação CSV dispensam checkpoints.

Para cada tick lógico, concatenar os frames na ordem do arquivo, mesmo quando houver outros ticks entre eles. Preservar a ordem interna de cada frame. O `entry_index` começa em zero para cada tick distinto e continua entre os frames desse tick. Usar esse índice nos erros de gravação, leitura e aplicação. Aplicar as entradas nessa ordem uma única vez e avançar a simulação uma vez por tick.

- **Versões Suportadas:** Leitores aceitam `ReplayHeader.version == 1 || ReplayHeader.version == 2` e rejeitam explicitamente `0` ou `>= 3` como versão não suportada.
- **Validação por Entrada (Sem Descarte Silencioso):** Toda `ReplayIntentEntry` é validada com diagnóstico de `(tick, entry_index, entity_id)`:
  - Em `version == 1`: presença de `engine_event.is_some()` é rejeitada (`v1` inválido).
  - Em `version == 1` e `version == 2`: exige **exclusividade estrita** entre `intent` e `engine_event` (ambos `Some` ou ambos `None` é rejeitado).
  - `ClientIntent { intent: None }` e `EngineEvent { event: None }` são rejeitados.
- **Somente na aplicação**, verificar se o alvo de `StopMovement` existe após as entradas anteriores do tick. Uma delas pode ter criado ou removido a entidade. Alvo ausente gera `ReplayError::Format` com o mesmo contexto `(tick, entry_index, entity_id)`.
- **Ressalva do Prost para Campos Desconhecidos e Regra de Versão:** Como o `prost` descarta tags Protobuf desconhecidas no `decode()`, não se pode prometer detectar toda tag futura desconhecida na mesma versão. Logo, **qualquer futura semântica obrigatória que leitores antigos não possam ignorar DEVE incrementar `ReplayHeader.version` (`>= 3`)**.
- **Sem Downgrade ou Reparo Especulativo:** Não há downgrade silencioso para `v1`, conversão automática nem reconstrução especulativa de eventos ausentes em arquivos `v1`.

### 7. Checkpoints, Verificação e Semântica do PR #75

Alinhado ao PR #75 (`fix/replay-checkpoints-v07-determinism`):
- O encerramento normal (`stop` / `SIGINT` / `MatchState::Ended`) grava um checkpoint terminal no último tick concluído (`completed_tick`), sem duplicar checkpoint periódico e sem certificar estado parcialmente mutado após erro fatal Lua.
- **Leitura vs. Verificação:** `ReplayPlayer::from_bytes` / `load_from_file` pode abrir arquivo sem checkpoints para playback ou CSV, mas `--verify` (`verify_determinism_with_instance`) **deve falhar explicitamente** (código `1`) quando `checkpoints.is_empty()`.
- **Alcance da verificação.** Tanto em v1 quanto em v2, a verificação compara o estado canônico apenas nos checkpoints gravados. O hash final exibido pela CLI, por si só, não comprova a existência de um checkpoint terminal.

#### Checkpoints na entrada em carência (P1.2)

**Produção (opção B).** Ao gravar em v2, solicitar um checkpoint sempre que a entrada em carência alterar de fato a velocidade ou a navegação conforme a seção 1. A solicitação deve partir da mutação ao vivo, independentemente de o gravador receber a entrada `StopMovement`. Uma entidade parada com navegação limpa, um rebind ativo ou um timeout com carência zero não geram checkpoint adicional.

Após o sucesso da simulação, registrar uma única vez o estado canônico da sala ao final do tick, mesmo com várias transições ou sem entradas de clientes. Um checkpoint periódico ou terminal no mesmo tick também atende à solicitação. Descartar solicitações pendentes em caso de falha. Manter o calendário periódico e a frequência de salvamento automático em disco. Reutilizar o `ReplayCheckpoint` e o algoritmo de hash existentes.

Essa política detecta a omissão da parada se os estados canônicos diferirem ao final do tick da transição. Diferenças que desapareçam dentro do próprio tick ou entre checkpoints posteriores podem passar despercebidas.

**Testes controlados (opção A).** Comparar em memória os hashes ao vivo e da reprodução após cada tick concluído, independentemente do calendário de gravação. Remover apenas a parada de um replay de teste, preservar o checkpoint da transição e exigir uma divergência naquele tick. Incluir um controle em que a expiração faça os hashes terminais voltarem a coincidir.

## Consequências

**Positivas:**
- **Determinismo na Carência:** Entidades em movimento/navegação que entram em carência passam a produzir hashes idênticos ao vivo e na reprodução `.loci`.
- **Event Sourcing Limpo:** Preserva ADR-0010, ADR-0014 e ADR-0022 sem poluir callbacks Lua, pacotes de rede ou hash canônico.
- **Evolução Segura:** `v1` segue legível para auditorias históricas enquanto `v2` traz eventos tipados e validados.

**Negativas:**
- **Coordenação com Consumidores Externos:** Consumidores como a `loci-arena` que usam o mesmo binário para `--record` e `--verify` precisam atualizar para o binário com suporte `v2` (preservando um binário original `v0.6.5-rev.8`/`d07279e` para auditoria estrita `v1`).
- **Atualização de Literais Prost:** Testes Rust que instanciam `ReplayIntentEntry` diretamente devem incluir `engine_event: None`.

## Implementação

O [plano de implementação](../../roadmap-specs/phase7-replay-engine-events-plan.md) foi aprovado com esta ADR em `2026-12-21`. Iniciar os cinco commits de implementação a partir de `develop` após a integração da documentação. O [PR #75](https://github.com/Loci2D/loci2d/pull/75) foi integrado a `develop` em `c7085c9`. Preservar os checkpoints terminais e registrar as entradas somente após o sucesso da simulação.

A [issue #76](https://github.com/Loci2D/loci2d/issues/76) acompanha o overflow em debug observado em 11 dos 32 replays históricos da Rodada 2 em `src/world/physics/collision.rs:292/316`. A física permanece fora do escopo desta mudança.
