# Roadmap da Fase 6.5: Validação, DX & Estabilização de API

> **Reference ADRs:** [ADR-0015](adr/pt/0015-estrutura-roadmap-dedicado-fase6.5-validacao-dx.md)
>
> 🌐 *Read this in [English](phase6.5-roadmap.md)*

Este documento detalha os sub-marcos para a Fase 6.5 do projeto **loci2d**. A Fase 6.5 atua como uma "pausa estratégica" (v0.6.x) para consolidar as funcionalidades principais do motor em um ecossistema multiplayer jogável e amigável para desenvolvedores antes de introduzir a infraestrutura de múltiplas salas.

---

## 6.5.0-1: Modelo de Dados de Entidade & Propriedades Globais
> **Reference ADRs:** [ADR-0014](adr/pt/0014-scripting-embutido-lua-e-command-buffer.md) · [ADR-0016](adr/pt/0016-propriedades-de-entidade-orientadas-a-dados-e-agnosticismo.md)
> **Spec:** [phase6.5.0-1-data-model-spec.md](roadmap-specs/phase6.5.0-1-data-model-spec.md)

* [x] **Sistema de Propriedades de Entidade:**
  - Adicionar um mapa chave-valor flexível na struct `Entity` no Rust.
* [x] **Interface de Propriedades no Lua:**
  - Expor `Loci.get_entity_property` e `Loci.Commands.set_property`.
* [x] **Metadados Globais da Partida:**
  - Permitir que o Lua gerencie variáveis globais (placar, etc.) via o sistema de propriedades genéricas (`globals`).

---

## 6.5.0-2: Ciclo de Vida da Partida & Timers
> **Spec:** [phase6.5.0-2-match-lifecycle-spec.md](roadmap-specs/phase6.5.0-2-match-lifecycle-spec.md)

* [x] **Máquina de Estado do Ciclo de Vida da Partida:**
  - Introduzir uma máquina de estados `Pausado`/`Em Execução`/`Encerrado` para a instância.
  - Expor comandos de `start_match`, `pause_match` e `end_match`.
* [x] **Sistema de Timers e Cooldowns:**
  - Expor `Loci.Commands.start_timer` e o callback `on_timer_complete`.

---

## 6.5.0-3: Ações de Gameplay & Configuração de Física
> **Spec:** [phase6.5.0-3-gameplay-actions-spec.md](roadmap-specs/phase6.5.0-3-gameplay-actions-spec.md)

* [x] **Despacho de Ações/Habilidades:**
  - Expandir o `ActionIntent` com campo `target_direction` e rotear para o callback `on_action`.
* [x] **Spawn Dinâmico de Entidades:**
  - Resolver o stub do `SpawnEntity` no CommandBuffer.
* [x] **Configuração de Física por Entidade:**
  - Expor `Loci.Commands.set_move_speed(entity_id, speed)` (resolve [Issue #4](https://github.com/lamfsantos/loci2d/issues/4)).

---

## 6.5.1: Arquitetura, Segurança & Validação de Determinismo

* [x] **Separação Estrita entre Estado e Scripting:**
  - Desacoplar o estado canônico da partida (física determinística pura, dados espaciais) da execução dos scripts Lua.
* [x] **Camada Segura de Despacho:**
  - Implementar uma camada segura de envio de comandos/intenções para scripts Lua, evitando corrupção direta de estado e preservando a integridade dos replays.
* [x] **Suíte CI de Determinismo & Benchmarks:**
  - Estabelecer uma suíte de testes de Integração Contínua (CI) rigorosa multiplataforma para provar matematicamente o determinismo do ponto-fixo `I16F16` entre arquiteturas ARM64 e x86_64.
  - Atualizar o `benchmark.rs` e os testes base para estressar as Ações de Gameplay em Lua e garantir que o determinismo seja mantido.

---

## 6.5.2: Refinamento da API & Preparação para SDKs

* [x] **Interceptação Estrita de Intents (Correção da Camada Segura):**
  - Refatorar `intent_handler.rs` para que `Intent::Move` e `Intent::MoveToPos` não mutem diretamente a velocidade e navegação da Entidade.
  - Expor novos hooks Lua (`on_move_intent(entity_id, dir_x, dir_y)`) permitindo que scripts validem e apliquem movimento via `Loci.Commands`.
* [x] **Consistência da API Lua & Getters:**
  - Padronizar argumentos Vector2 na API Lua (ex: `on_action`, `set_position`) para que aceitem formatos consistentes.
  - Implementar Getters básicos (`get_velocity`, `get_move_speed`, `get_entity_name`) para evitar duplicação de estado no Lua.
* [x] **Extensibilidade de Blueprints:**
  - Melhorar `SpawnEntity` para aceitar parâmetros de configuração (ou integrar um registry) em vez de fixar (hardcode) EntityType e Componentes.
* [x] **Ergonomia da API para Skills (Suporte a MOBA):**
  - Adicionar `Loci.get_entities_in_radius` para Spatial Queries (skills em área).
  - Expor métodos matemáticos em fixed-point (`distance_to`, `normalize`, `length`) no `DeterministicVector2` para evitar perda de determinismo com ponto flutuante.

---

## 6.5.3: SDKs & Wrappers para Clientes
> **Specs:** [phase6.5.3-love2d-sdk-spec.md](roadmap-specs/phase6.5.3-love2d-sdk-spec.md) · [phase6.5.3-1-client-sdk-ergonomics-and-events-spec.md](roadmap-specs/phase6.5.3-1-client-sdk-ergonomics-and-events-spec.md)

* [x] **Spec do SDK Love2D:** Escrever `phase6.5.3-love2d-sdk-spec.md` detalhando a arquitetura do cliente, garantindo que o netcode fique totalmente abstraído dos devs.
* [x] **Wrapper para Love2D (`loci_client.lua`):** (PRIORIDADE)
  - Criar um módulo Lua leve para desenvolvedores Love2D conectarem-se ao motor sem esforço, abstraindo sockets UDP e Protobuf completamente.
* [x] **Fase 6.5.3-1: Abstração de Entidades em Alto Nível & Cast Automático:**
  - Criar objetos `Entity` em memória com metatabelas no wrapper para conversão automática de propriedades para números/booleanos e acesso direto (`entity.hp`).
* [x] **Fase 6.5.3-1: Broadcast de Ações & Estado da Partida:**
  - Estender Protobuf com `ActionBroadcast` transiente e `MatchLifecycleState`, atualizando servidor e SDK para disparar `on_action_cast` e `on_match_state_changed`.

---

## 6.5.4: Exemplos de Referência & Templates

* [x] **MVP Arena 3v3 (Love2D):** Construído e validado em playtest o jogo 3v3 externo [Loci Arena (`loci-arena`)](https://github.com/Loci2D/loci-arena) usando o `sdk-love2d`.
* [x] **Template Padrão de Jogo em Lua:** Criado o template modular em [`examples/lua-template/`](../examples/lua-template/README.md) (`main.lua` + `src/`) com os 14 callbacks oficiais documentados e testes automatizados de VFS/replay em [`tests/lua_template_test.rs`](../tests/lua_template_test.rs).
* [x] **Refatorar Exemplo CLI:** Atualizado o cliente headless em Rust ([`src/bin/client.rs`](../src/bin/client.rs)) com `--server`, retomada por `session_token`, `ActionBroadcast`, `globals`, `properties`/`radius` de entidades, `StaticObstacleState` e testes unitários.

---

## 6.5.5: Documentação Acessível

* [x] **Tutorial de Início Rápido (Quickstart):**
  - Criado o tutorial prático "Seu Primeiro Jogo Multiplayer em 15 Minutos" ([quickstart.pt-BR.md](guides/quickstart.pt-BR.md) · [quickstart.md](guides/quickstart.md)).
* [x] **Container de Quickstart (Docker):**
  - Adicionados [`Dockerfile`](../Dockerfile), [`.dockerignore`](../.dockerignore) e [`docker-compose.yml`](../docker-compose.yml) para teste de início rápido sem instalação prévia e verificação de replays.
* [x] **Referência da API Lua:**
  - Criar uma referência completa e didática da API de scripting em Lua com exemplos prontos para uso em todos os callbacks do motor ([lua-scripting-api.pt-BR.md](guides/lua-scripting-api.pt-BR.md)).

---

## 6.5.6: Playtesting em LAN & Feedback Empírico
> **Relatório de Validação:** [phase6.5-validation-report.pt-BR.md](phase6.5-validation-report.pt-BR.md) · **Rascunho da Próxima Fase:** [phase7-multi-room-and-wan-spec.md](roadmap-specs/phase7-multi-room-and-wan-spec.md)

* [x] **Sessões Multi-Dispositivo:**
  - Executado playtest físico estendido 3v3 em LAN com estudantes (`loci-arena`, Card `#115` do Trello) com resolução dos bugs de UX/DX/engine levantados. *(Exceção aceita: `.loci`/CSVs brutos não foram preservados na sessão e os alunos entraram em férias; coleta empírica em rede real transferida para o playtest WAN da Fase 7.)*
* [x] **Métricas de Estabilidade de Rede (Loopback & Mitigação Automatizada):**
  - Adicionado filtro monotônico compartilhado `last_movement_sequence_id` (`MoveIntent` + `MoveToPositionIntent`) e contadores `NetworkDiagnostics` (`src/world/session.rs`, `src/world/instance.rs`, `tests/move_sequence_ordering_test.rs`), validados `5.412 / 5.412` replays bit-exact no `loci2d v0.6.5-rev.8` na Rodada 2 do `loci-arena` (`0` divergências) e medida estabilidade UDP isolada a 30 Hz em loopback com 6 clientes (`450/450` ticks, `tick_dt p99 = 35,605 ms < 45 ms`, `174/174` movimentos atrasados descartados). Latência e dessincronização em LAN física seguem pendentes de medição empírica na Fase 7.

> [!NOTE]
> **Fase 6.5 encerrada com ressalvas documentadas — 2026-12-18:**
>
> Os objetivos centrais de estabilização da engine, ergonomia da API, determinismo e validação funcional foram atingidos.
>
> A validação quantitativa em rede física permaneceu parcialmente pendente pela ausência de telemetria durante o playtest presencial (além de o gate integrado da Rodada 2 no `loci-arena` permanecer em `GATE FAIL` por dois itens em repositórios irmãos). A equipe aceitou essa limitação com base nas evidências automatizadas e em loopback disponíveis e transferiu a coleta empírica para o playtest WAN da Fase 7.
>
> O encerramento da fase encerra a pausa da [ADR-0015](adr/pt/0015-estrutura-roadmap-dedicado-fase6.5-validacao-dx.md) e autoriza a retomada do desenvolvimento estrutural previsto para a `v0.7`. Veja [phase6.5-validation-report.pt-BR.md](phase6.5-validation-report.pt-BR.md).

---

## Trabalhos Futuros (Fora do Escopo do MVP da Fase 6.5)

* [ ] **Wrapper para Godot 4 (`LociClient.gd`):** Construir um módulo cliente ergonômico em GDScript para eliminar o boilerplate de sockets UDP e decodificação Protobuf para os usuários finais.
* [ ] **SDK para Python:** Expor um SDK Python para treinamento de IA, análise de dados ou prototipagem rápida.
* [ ] **Refatorar Exemplo Godot:** Reconstruir a demo em Godot usando o novo SDK `LociClient.gd`.
* [ ] **Refatorar Exemplo Python:** Demonstrar interações básicas usando o novo SDK Python.
