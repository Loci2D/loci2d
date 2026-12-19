# Relatório de Validação e Encerramento da Fase 6.5 (`v0.6.x`)

> 🌐 *Read this in [English](phase6.5-validation-report.md)*
>
> **Status:** Concluído (`2026-12-18`) — Pausa estratégica ([ADR-0015](adr/pt/0015-estrutura-roadmap-dedicado-fase6.5-validacao-dx.md)) encerrada  
> **Roadmaps:** [phase6.5-roadmap.pt-BR.md](phase6.5-roadmap.pt-BR.md) · [roadmap.pt-BR.md](roadmap.pt-BR.md)  
> **Rascunho da Próxima Fase:** [phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md)

---

## Resumo Executivo

A Fase 6.5 (`v0.6.x`) pausou temporariamente novas funcionalidades estruturais para consolidar determinismo, ergonomia de scripting Lua, SDKs de cliente, templates modulares, documentação de entrada e validação multiplayer em torno do jogo 3v3 externo [Loci Arena (`loci-arena`)](https://github.com/Loci2D/loci-arena).

Com a conclusão da **Fase 6.5.6** (filtro monotônico por sessão `last_move_sequence_id` para `MoveIntent`, benchmark isolado de estabilidade UDP em 30 Hz e consolidação das evidências empíricas e automatizadas), todos os sub-marcos da Fase 6.5 (`6.5.0` a `6.5.6`) estão concluídos e o congelamento de features da [ADR-0015](adr/pt/0015-estrutura-roadmap-dedicado-fase6.5-validacao-dx.md) é encerrado.

---

## 1. Playtest Físico 3v3 em LAN (Evidência Empírica Qualitativa & Nota de Transparência)

Foi realizada uma sessão estendida de playtest físico 3v3 em LAN com estudantes usando o `loci-arena` (`sdk-love2d` + `loci2d`, registrada no Card `#115` do Trello, `2026-12-03`).

> [!NOTE]
> **Transparência sobre Telemetria Empírica:** Os arquivos `.loci` de replay e os CSVs `network_stats_*.csv` **não** foram gravados durante aquela sessão presencial em LAN (uma falha operacional coletiva da equipe). Como os estudantes já entraram em férias escolares, não é viável repetir o playtest físico presencialmente nos próximos meses. Para não travar a Fase 7 desnecessariamente, essa lacuna foi mitigada por três frentes: (a) registro e correção dos bugs de gameplay/UX/engine percebidos na sessão, (b) execução de bateria massiva automatizada (`cpu_suite` no `loci-arena`) somada a benchmarks isolados UDP em 30 Hz no `loci2d`, e (c) previsão de gravação automática obrigatória de `.loci` e telemetria WAN no próximo playtest remoto pela internet ([phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md)).

### Resultados Concretos Derivados do Playtest e Verificação Posterior
- **Raio de Colisão em Runtime (`#127` / `#128`):** Adicionado `set_collider_radius` e propagação via `EntityState.radius_bits` para alinhar escala visual e área de colisão por arquétipo.
- **Magnitude de Mira em Skills (`#126`):** Preservada a distância/magnitude da mira nas ações para resolução de alcance.
- **Nome de Jogador no Snapshot (`#131`):** Exposição limpa de `EntityState.name` no `sdk-love2d` para placas de nome e placar KDA.
- **Correções de Física, Dash e Determinismo (`#149`, `#152`, `#153`, `#169`):** Resolução de penetração de obstáculos sob contato entre jogadores, consistência de distância de dash, casos de divergência em replays `.loci` e limite de instruções Lua no tick em 3v3.

---

## 2. Validação Quantitativa & Métricas de Estabilidade de Rede

### 2.1 Benchmarks Isolados da Engine `loci2d` e UDP 30 Hz

Executados localmente em `Linux 7.0.0-48-generic x86_64` (`13th Gen Intel(R) Core(TM) i5-1334U`) em modo `--release` após a adição do filtro `last_move_sequence_id`:

1. **CPU do Núcleo & Determinismo com 20 Jogadores (`cargo run --release --locked --offline --bin benchmark`):**
   - **100 entidades ativas × 10.000 ticks (com VM Lua):** `35.660,84 ms` no total, **`3.566,08 µs/tick`** (`10,698%` do orçamento de `33,33 ms` de um frame a 30 Hz).
   - **Verificação de replay de 3.000 ticks e 20 jogadores:** `219` frames, `50` checkpoints verificados (`0` dessincronizações). SHA-256 final: `e07f3b42eff61904effc28893273a4afe52d9e96acc0b255cb12086c205a3de7`.

2. **Soak UDP Isolado a 30 Hz com 6 Clientes (3v3) e Injeção de Pacotes Fora de Ordem:**
   - **Comando:** `LOCI_LOG=warn cargo test --release --locked --offline --test move_sequence_ordering_test measure_30hz_6p_udp_tick_stability_and_replay -- --ignored --nocapture`
   - **Script:** [`examples/lua-template/main.lua`](../examples/lua-template/main.lua)
   - **Duração / Snapshots:** `15,00 s`, `456` snapshots `WorldState` recebidos (`last_world_tick = 455`)
   - **`tick_dt` entre snapshots:** `p50 = 33,314 ms`, `p95 = 34,862 ms`, **`p99 = 35,586 ms`**, `máx = 36,399 ms` (meta `< 45,0 ms` a 30 Hz)
   - **RTT UDP do Join ACK (loopback, 6 clientes):** `mín = 33,043 ms`, `média = 33,874 ms`, `máx = 35,913 ms` (inclui espera da borda de tick a 30 Hz)
   - **Tamanho do pacote `WorldState` codificado:** `mín = 261 B`, `média = 944,2 B`, `máx = 1.430 B`
   - **Injeção de `MoveIntent` fora de ordem:** `174` pacotes `MoveIntent` atrasados injetados e descartados corretamente
   - **RSS do processo (`VmRSS`):** `6,11 MB`
   - **Paridade Ao Vivo vs Replay:** `155` frames, `7/7` checkpoints verificados (`0` dessincronizações). SHA-256 final: `eae852da064ef382947ebb6f1ec5532e52a37af2f1b9346706da447a8e1eedb5`

### 2.2 Suíte Automatizada Externa 3v3 (`loci-arena` Rodada 1 vs Rodada 2)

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
> **Nota sobre Artefato de Medição:** Na Rodada 2, todos os 12 segmentos soak registraram `tick_dt_p50_ms = 0,0 ms` e `p99 = 678–822 ms` porque a thread Python do soak compartilhava o mesmo processo/GIL com 12 workers chaos e 2 workers SDK enquanto carimbava pacotes em lote no `LociProtoClient.poll(now)`. O `loci-arena` já corrigiu a instrumentação isolando o `soak_runner.py` em subprocesso separado; a Rodada 1 sem esse artefato mediu `36,31 ms` de p99, corroborado pelo benchmark isolado de 30 Hz do `loci2d` (`p99 = 35,586 ms`).

### 2.3 Endurecimento da Engine Entregue na 6.5.6

- **Filtro monotônico por sessão `last_move_sequence_id`** ([`src/world/session.rs`](../src/world/session.rs), [`src/world/instance.rs`](../src/world/instance.rs), [`tests/move_sequence_ordering_test.rs`](../tests/move_sequence_ordering_test.rs)):
  - Descarta pacotes `MoveIntent` atrasados ou duplicados com `0 < sequence_id <= last_move_sequence_id` **antes** da execução Lua e da gravação de replay, evitando que um pacote UDP antigo sobrescreva um `move(0, 0)` mais recente e preservando paridade bit-exact de replays `.loci`.
  - Preserva compatibilidade com `sequence_id == 0`, isola sequências de outros intents (`Ping`, `Action`, `MoveToPos`) e reseta `last_move_sequence_id` apenas em retomada após grace period ou troca real de `SocketAddr`.

### 2.4 Rastreamento Transparente das Pendências em Repositórios Irmãos (Gate da Rodada 3)

O gate automático da Rodada 2 no `loci-arena` segue atualmente como **`GATE FAIL`** por dois itens triados fora do `loci2d` (`loci-arena/docs/qa-round2-fixes-spec.md`), em andamento para a Rodada 3 nos repositórios irmãos:

1. **`loci-arena` — `out_of_bounds` (`25 / 5.000` = `0,5%`, `0` jogadores vivos):** Todas as 25 ocorrências foram de jogadores mortos empurrados para fora dos limites porque `mark_dead` mantinha colisão física sólida.
2. **`sdk-love2d` — `sdk_server_kept_moving` (`7 / 400` = `1,75%`, apenas no perfil `rough`):** A Camada 1 no `sdk-love2d` (reconciliação de stop orientada a snapshot + janela escalonada de redundância) complementa a Camada 2 (`last_move_sequence_id`) já entregue no `loci2d`.

---

## 3. Justificativa para Encerramento da Fase 6.5 & Próximos Passos

1. **Objetivos centrais da Fase 6.5 atingidos:** Scripting Lua determinístico (`5.412/5.412` replays verificados), `sdk-love2d`, template modular (`examples/lua-template/`), cliente CLI refatorado (`src/bin/client.rs`), Quickstart bilíngue + container Docker e benchmarks isolados de estabilidade concluídos.
2. **Coleta empírica em rede real migrada para o Playtest pela Internet na Fase 7:** Manter a pausa da [ADR-0015](adr/pt/0015-estrutura-roadmap-dedicado-fase6.5-validacao-dx.md) congelada até o retorno das aulas travaria a evolução do projeto. Em vez disso, a spec [phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md) alinha o MVP multi-salas da Fase 7 com melhorias de netcode WAN e gravação automática de `.loci` + telemetria para um playtest remoto com os estudantes nas férias em VPS pública.
