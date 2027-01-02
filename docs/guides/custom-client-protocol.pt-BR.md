# Guia de Protocolo para Clientes Customizados (UDP + Protobuf)

> 🌐 *Read in [English](custom-client-protocol.md)*
>
> 🔗 *Esquema:* [`proto/game_packets.proto`](../../proto/game_packets.proto) · *SDK oficial Love2D:* [`Loci2D/sdk-love2d`](https://github.com/Loci2D/sdk-love2d)

Se você está criando um jogo ou bot em outra engine/linguagem (Godot, Unity, Raylib, Python, Go, C++, etc.) sem um SDK oficial, você **não** precisa implementar merge de deltas, remontagem de fragmentos ou sincronização de obstáculos em chunks logo no primeiro dia.

O `loci2d` usa **negociação de capacidades por sessão** (`JoinIntent.client_capabilities`), oferecendo uma **escada progressiva de 3 níveis**. Clientes Nível 1 e Nível 3 podem inclusive conviver na **mesma sala**.

---

## A Escada Progressiva de 3 Níveis

| Nível | `JoinIntent.client_capabilities` | O que você precisa implementar | Ideal para |
| :--- | :---: | :--- | :--- |
| **Nível 1 · Full Snapshot** | `0` *(default Proto3)* | `Join` + `Move`/`Action`/`Ping` + ler `WorldState` completo (datagrama único) | Prototipação, LAN, bots, outras engines |
| **Nível 2 · Obstáculos Versionados** | `1` (`CAP_VERSIONED_OBSTACLES`) | Nível 1 + remontagem de `ObstacleSyncChunk` e reparo via `ObstacleSyncRequest` | Mapas com muitos obstáculos estáticos ou dinâmicos |
| **Nível 3 · WAN Completo** | `3` (`CAP_VERSIONED_OBSTACLES \| CAP_DELTA_STATE`) | Nível 2 + merge de deltas + remontagem de `WorldStateFragment` + `ack_snapshot_tick` / `request_keyframe` | Produção em WAN / redes móveis |

---

## Passo a Passo: Cliente Mínimo Nível 1 (`client_capabilities = 0`)

### 1. Gere os bindings Protobuf
Compile [`proto/game_packets.proto`](../../proto/game_packets.proto) com `protoc` (ou o gerador Proto3 da sua engine) para a sua linguagem.

### 2. Envie o `JoinIntent`
Envie um `GamePacket` via UDP para o servidor (padrão `127.0.0.1:8080`):

```text
GamePacket {
  sequence_id: 1,                  // estritamente crescente e > 0
  timestamp: <unix_ms>,
  room_id: 0,                      // 0 = sala padrão/lobby
  session_epoch: 0,                // 0 antes do join
  intent: JoinIntent {
    player_name: "Alice",
    schema_version: 1,
    client_capabilities: 0,        // Nível 1: Full Snapshot (default Proto3)
    // access_token: "<convite>",  // apenas se a sala exigir convite
  }
}
```

### 3. Guarde o escopo da sessão retornado em `ServerResponse`
Em caso de sucesso (`status == "joined"` ou `"resumed"`), salve:
- `room_id` (ID resolvido da sala)
- `session_epoch` (época não zero da conexão)
- `entity_id` (ID autoritativo da sua entidade — **não** faça lookup por nome)
- `session_token` (credencial opaca para reconexão; nunca grave em logs)

### 4. Ecoe o escopo nos intents de gameplay
Em todo `GamePacket` seguinte (`MoveIntent`, `MoveToPositionIntent`, `ActionIntent`, `PingIntent`, `DisconnectIntent`):
- Preencha `room_id` e `session_epoch` com os valores recebidos no `ServerResponse`.
- Incremente `sequence_id` estritamente (`1, 2, 3, ...`). O servidor descarta pacotes `MoveIntent` / `MoveToPositionIntent` atrasados ou duplicados com `sequence_id <= last_movement_sequence_id`.
- Converta coordenadas/velocidades usando ponto fixo `I16F16`:
  - `valor_float = bits / 65536.0`
  - `bits = round(valor_float * 65536.0)`

### 5. Renderize direto a partir de `ServerPacket.world_state`
No Nível 1, cada tick envia um único `ServerPacket { world_state }` não fragmentado:
- `is_delta` é `false` e `baseline_tick` é `0`.
- `entities`, `globals`, `actions` e `obstacles` trazem o **estado autoritativo completo**.
- `ServerPacket.ack_movement_sequence_id` informa o maior `sequence_id` de movimento já consumido pelo servidor.
- `PingIntent` retorna um `Pong` correlacionado com `client_sequence_id`, `client_timestamp`, `server_tick` e `server_hold_us` para medição precisa de RTT.

### 6. Reconexão / Retomada
Para retomar após timeout ou queda de socket, envie um novo `JoinIntent` com o `session_token` salvo.
- Se o servidor responder `status == "resumed"`, atualize `room_id`, `session_epoch` e `entity_id` com os valores da resposta.
- Retomadas após *grace period* ou troca de porta/socket abrem uma nova `session_epoch` e reiniciam o rastreamento de sequência de movimento no servidor.

---

## Aviso sobre MTU / WAN

Como o Nível 1 envia todas as entidades, propriedades, globais e obstáculos estáticos em um **único datagrama UDP não fragmentado**, mapas grandes ou jogos com muitas propriedades podem ultrapassar o MTU típico de UDP (`~1.200 B`). Em LAN/loopback isso funciona muito bem para prototipação e bots; em WAN pública ou redes móveis, datagramas grandes podem sofrer fragmentação IP ou perda de pacotes.

---

## Evoluindo para Nível 2 e Nível 3

Quando seu protótipo avançar para playtests em WAN/internet:
1. **Nível 2 (`client_capabilities = 1`):** Os `obstacles` saem do `WorldState` e passam a chegar em chunks `ObstacleSyncChunk` `<= 1.200 B` versionados por `obstacles_version`. Solicite chunks faltantes via `ObstacleSyncRequest`.
2. **Nível 3 (`client_capabilities = 3`):** Mantenha um cache local de entidades/propriedades/globais, aplique deltas (`is_delta = true`) sobre `baseline_tick`, remonte `WorldStateFragment` atomicamente (`<= 1.200 B` por datagrama, máx. 64 fragmentos), envie `ack_snapshot_tick` periodicamente (`<= 150–200 ms`) e use `request_keyframe = true` se perder a baseline local.

Para os detalhes completos do contrato de rede, veja a [ADR-0022](../adr/pt/0022-protocolo-unificado-v07-multi-sala-e-sincronizacao-wan.md).

Se você estiver usando **LÖVE (Love2D)**, o SDK oficial [`Loci2D/sdk-love2d`](https://github.com/Loci2D/sdk-love2d) já expõe os dois modos via `sync_mode = "full" | "wan"` em `loci.connect_with(options)`.
