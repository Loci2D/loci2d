# Relatório de Validação e Encerramento da Fase 6.5 (`v0.6.x`)

> 🌐 *Read this in [English](phase6.5-validation-report.md)*
>
> **Status:** Encerrada com ressalvas documentadas (`2026-12-18`) — Pausa estratégica ([ADR-0015](adr/pt/0015-estrutura-roadmap-dedicado-fase6.5-validacao-dx.md)) encerrada
> **Roadmaps:** [phase6.5-roadmap.pt-BR.md](phase6.5-roadmap.pt-BR.md) · [roadmap.pt-BR.md](roadmap.pt-BR.md)
> **Rascunho da Próxima Fase:** [phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md)

---

## Resumo Executivo

A Fase 6.5 (`v0.6.x`) pausou temporariamente novas funcionalidades estruturais para consolidar determinismo, ergonomia de scripting Lua, SDKs de cliente, templates modulares, documentação de entrada e validação multiplayer em torno do jogo 3v3 externo [Loci Arena (`loci-arena`)](https://github.com/Loci2D/loci-arena).

Com a **Fase 6.5.6** (filtro monotônico compartilhado por sessão `last_movement_sequence_id` cobrindo `MoveIntent` e `MoveToPositionIntent`, contadores `NetworkDiagnostics` no servidor, benchmark isolado UDP em 30 Hz via loopback e consolidação transparente das evidências empíricas e automatizadas), a Fase 6.5 é **encerrada com ressalvas documentadas**, autorizando a retomada do desenvolvimento estrutural da `v0.7` sob a [ADR-0015](adr/pt/0015-estrutura-roadmap-dedicado-fase6.5-validacao-dx.md).

### Separação do Alcance das Evidências

| Frente de Evidência | Versão / Escopo | O Que Foi Validado | Ressalva / Pendência |
| :--- | :--- | :--- | :--- |
| **Playtest Físico 3v3 em LAN** | `loci-arena` + `sdk-love2d` + `loci2d` (Card `#115`, `2026-12-03`) | Sessão multi-dispositivo com estudantes; bugs de UX/DX/engine registrados e corrigidos | Arquivos `.loci` e CSVs de latência/dessincronização em LAN **não** foram salvos (**pendente**; coleta transferida para o playtest WAN da Fase 7) |
| **QA Automatizada Externa (`cpu_suite` Rodada 2)** | `loci2d v0.6.5-rev.8` + `sdk-love2d v0.6.9` (`2026-12-18`) | `5.412/5.412` replays bit-exact, `0` penetrações/erros de runtime, soak `12×600s` com RSS `18,4–19,43 MB` | Gate integrado segue como **`GATE FAIL`** por 2 itens em repositórios irmãos (`loci-arena` colisão de mortos; `sdk-love2d` parada em rede `rough`) |
| **Commit Atual do `loci2d` (PR da Fase 6.5.6)** | `feat/phase6.5.6-move-seq-and-validation` | `10` testes de ordenação de movimento e UDP ao vivo, contadores `NetworkDiagnostics`, benchmark loopback 30 Hz com 6 clientes (`450/450` ticks, `p99 = 35,605 ms`, `174/174` movimentos atrasados descartados, `7/7` checkpoints) e benchmark CPU | Medido em loopback; gate integrado da Rodada 3 roda após os fixes nos repositórios irmãos |

---

## 1. Playtest Físico 3v3 em LAN (Evidência Empírica Qualitativa & Nota de Transparência)

Foi realizada uma sessão estendida de playtest físico 3v3 em LAN com estudantes usando o `loci-arena` (`sdk-love2d` + `loci2d`, registrada no Card `#115` do Trello, `2026-12-03`).

> [!NOTE]
> **Exceção Aceita ao Critério Quantitativo Original em LAN:** Os arquivos `.loci` de replay e os CSVs `network_stats_*.csv` **não** foram gravados durante aquela sessão presencial em LAN (falha operacional coletiva da equipe). Como os estudantes já entraram em férias escolares, não é viável repetir o playtest físico presencialmente nos próximos meses. Para não travar a `v0.7`, a equipe aceita formalmente essa exceção com base em: (a) registro e correção dos problemas de gameplay/UX/engine observados na sessão, (b) validação automatizada 3v3 (`loci-arena` Rodada 2) somada a benchmarks isolados UDP em 30 Hz via loopback no `loci2d`, e (c) transferência da coleta empírica em rede real para o playtest pela internet na Fase 7 com gravação automática obrigatória ([phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md)).

### Resultados Concretos Derivados do Playtest e Verificação Posterior
- **Raio de Colisão em Runtime (`#127` / `#128`):** Adicionado `set_collider_radius` e propagação via `EntityState.radius_bits` para alinhar escala visual e área de colisão por arquétipo.
- **Magnitude de Mira em Skills (`#126`):** Preservada a distância/magnitude da mira nas ações para resolução de alcance.
- **Nome de Jogador no Snapshot (`#131`):** Exposição limpa de `EntityState.name` no `sdk-love2d` para placas de nome e placar KDA.
- **Correções de Física, Dash e Determinismo (`#149`, `#152`, `#153`, `#169`):** Resolução de penetração de obstáculos sob contato entre jogadores, consistência de distância de dash, casos de divergência em replays `.loci` e limite de instruções Lua no tick em 3v3.

---

## 2. Validação Quantitativa & Métricas de Estabilidade de Rede

### 2.1 Benchmarks Isolados da Engine `loci2d` e UDP 30 Hz em Loopback

Executados localmente em `Linux 7.0.0-48-generic x86_64` (`13th Gen Intel(R) Core(TM) i5-1334U`) em modo `--release` após a adição do filtro `last_movement_sequence_id` e dos contadores `NetworkDiagnostics`:

1. **CPU do Núcleo & Determinismo com 20 Jogadores (`cargo run --release --locked --offline --bin benchmark`):**
   - **100 entidades ativas × 10.000 ticks (com VM Lua):** `35.660,84 ms` no total, **`3.566,08 µs/tick`** (`10,698%` do orçamento de `33,33 ms` de um frame a 30 Hz).
   - **Verificação de replay de 3.000 ticks e 20 jogadores:** `219` frames, `50` checkpoints verificados (`0` dessincronizações). SHA-256 final: `e07f3b42eff61904effc28893273a4afe52d9e96acc0b255cb12086c205a3de7`.

2. **Soak UDP Isolado a 30 Hz com 6 Clientes (3v3) em Loopback e Injeção de Movimento Fora de Ordem:**
   - **Comando:** `LOCI_LOG=warn cargo test --release --locked --offline --test move_sequence_ordering_test measure_30hz_6p_udp_tick_stability_and_replay -- --ignored --nocapture`
   - **Script:** [`examples/lua-template/main.lua`](../examples/lua-template/main.lua)
   - **Janela de Medição:** `15,00 s` após aquecimento de `150 ms` e drenagem de sockets (`warmup_last_tick = 9`, `measured_ticks = 10..459`)
   - **Snapshots / Continuidade:** `450` snapshots `WorldState` recebidos, **`missed_ticks = 0`**, **`tick_gap_events = 0`**
   - **`tick_dt` entre snapshots:** `p50 = 33,358 ms`, `p95 = 34,584 ms`, **`p99 = 35,605 ms`**, `máx = 36,455 ms` (meta `< 45,0 ms` a 30 Hz)
   - **RTT UDP do Join ACK (loopback, 6 clientes):** `mín = 32,206 ms`, `média = 33,503 ms`, `máx = 34,813 ms` (inclui espera da borda de tick a 30 Hz)
   - **Tamanho do pacote `WorldState` codificado:** `mín = 758 B`, `média = 954,5 B`, `máx = 1.430 B`
   - **Filtro de Sequência de Movimento (cliente vs confirmado no servidor):** `1.068` intents de movimento recebidas no servidor, `174` pacotes atrasados enviados pelos clientes e **`174` descartes confirmados** por `NetworkDiagnostics` (`0` duplicados)
   - **RSS do processo (`VmRSS`):** `6,27 MB`
   - **Paridade Ao Vivo vs Replay:** `155` frames, `7/7` checkpoints verificados (`0` dessincronizações). SHA-256 final: `81e99d4076d86e3fb6507f96888b779a80bc068724fababefc3e4c361325020f`

### 2.2 Suíte Automatizada Externa 3v3 (`loci-arena` Rodada 1 vs Rodada 2 — `loci2d v0.6.5-rev.8`)

Fonte: `loci-arena/docs/qa/baseline-2026-12-18/` (Intel Core i7-12700, `11.191,9 s` / `3h06m`, `loci2d v0.6.5-rev.8`, `sdk-love2d v0.6.9`, `5.000` partidas chaos 3v3, `400` testes headless do SDK, `12 × 600 s` segmentos soak, `43.949` amostras de dash):

| Métrica / Assinatura | Rodada 1 (`2026-12-07`) | Rodada 2 (`2026-12-18`) | Resultado |
| :--- | :---: | :---: | :--- |
| `replay_diverged` + `soak_replay_diverged` | `4.224` + soaks | **`0`** (`5.412 / 5.412` OK) | **PASS** (100% bit-exact) |
| `obstacle_penetration` | `535` | **`0`** | **PASS** |
| `lua_or_rust_runtime_error` | `624` | **`0`** *(incl. limite 100k Lua)* | **PASS** |
| `dead_with_positive_hp` | `2` | **`0`** | **PASS** |
| `whirlwind_dash < 10u` (campo aberto) | `31,0%` (`4.905/15.804`) | **`0,0%`** (`0/190`) | **PASS** |
| RSS em soak `12 × 600s` | — | **`18,4 – 19,43 MB`** (`0` leaks) | **PASS** |
| `soak_max_p99_ms` | `36,31 ms` | `822,35 ms` *(artefato de GIL)* | Diagnosticado e corrigido na `cpu_suite` |

> [!NOTE]
> **Nota sobre Artefato de Medição:** Na Rodada 2, todos os 12 segmentos soak registraram `tick_dt_p50_ms = 0,0 ms` e `p99 = 678–822 ms` porque a thread Python do soak compartilhava o mesmo processo/GIL com 12 workers chaos e 2 workers SDK enquanto carimbava pacotes em lote no `LociProtoClient.poll(now)`. O `loci-arena` já corrigiu a instrumentação isolando o `soak_runner.py` em subprocesso separado; a Rodada 1 sem esse artefato mediu `36,31 ms` de p99, corroborado pelo benchmark isolado de 30 Hz do `loci2d` (`p99 = 35,605 ms`).

### 2.3 Endurecimento da Engine Entregue na 6.5.6

- **Filtro monotônico compartilhado por sessão `last_movement_sequence_id` e `NetworkDiagnostics`** ([`src/world/session.rs`](../src/world/session.rs), [`src/world/instance.rs`](../src/world/instance.rs), [`tests/move_sequence_ordering_test.rs`](../tests/move_sequence_ordering_test.rs)):
  - Compartilha um único contador monotônico entre as duas modalidades de locomoção (`MoveIntent` e `MoveToPositionIntent`), descartando pacotes atrasados ou duplicados com `0 < sequence_id <= last_movement_sequence_id` **antes** da execução Lua e da gravação de replay — evitando que pacotes antigos sobrescrevam um `move(0, 0)` mais recente ou cancelem uma navegação mais nova, preservando paridade bit-exact de `.loci`.
  - Preserva compatibilidade com `sequence_id == 0`, isola sequências não relacionadas a movimento (`Ping`, `Action`), avança em rejeições Lua e reseta `last_movement_sequence_id` apenas em retomada após grace period ou troca real de `SocketAddr`.
  - Expõe contadores não-canônicos `NetworkDiagnostics` (`movement_intents_received`, `stale_movement_dropped`, `duplicate_movement_dropped`) fora do hash determinístico de estado.

### 2.4 Rastreamento Transparente das Pendências em Repositórios Irmãos (Gate da Rodada 3)

O gate automático da Rodada 2 no `loci-arena` segue atualmente como **`GATE FAIL`** por dois itens triados fora do `loci2d` (`loci-arena/docs/qa-round2-fixes-spec.md`), em andamento para a Rodada 3 nos repositórios irmãos:

1. **`loci-arena` — `out_of_bounds` (`25 / 5.000` = `0,5%`, `0` jogadores vivos):** Todas as 25 ocorrências foram de jogadores mortos empurrados para fora dos limites porque `mark_dead` mantinha colisão física sólida.
2. **`sdk-love2d` — `sdk_server_kept_moving` (`7 / 400` = `1,75%`, apenas no perfil `rough`):** A Camada 1 no `sdk-love2d` (reconciliação de stop orientada a snapshot + janela escalonada de redundância) complementa a Camada 2 (`last_movement_sequence_id`) já entregue no `loci2d`.

---

## 3. Justificativa para Encerramento da Fase 6.5 & Próximos Passos

1. **Objetivos centrais da engine e DX atingidos:** Scripting Lua determinístico, `sdk-love2d`, template modular (`examples/lua-template/`), cliente CLI refatorado (`src/bin/client.rs`), Quickstart bilíngue + container Docker e benchmarks isolados de estabilidade concluídos.
2. **Coleta empírica em rede real migrada para o Playtest pela Internet na Fase 7:** Manter a pausa da [ADR-0015](adr/pt/0015-estrutura-roadmap-dedicado-fase6.5-validacao-dx.md) congelada até o retorno das aulas travaria a evolução do projeto. Em vez disso, a spec [phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md) alinha o MVP multi-salas da Fase 7 com melhorias de netcode WAN e gravação automática de `.loci` + telemetria para um playtest remoto com os estudantes nas férias em VPS pública.
