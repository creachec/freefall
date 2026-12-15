# Freefall Windows — Controle do PC por Voz (Estilo Skydive)

Fork de [walidboulanouar/freefall](https://github.com/walidboulanouar/freefall) sincronizado com `upstream/main` (`draw`/`answer`, `TASK_HISTORY`, respostas faladas desligadas por padrão) e adaptado para **Windows 10/11** com experiência completa de **controle do computador falando pelo microfone** (inspirada no Skydive), foco em **ultra-baixa latência** e operação sem depender de chave `GEMINI_API_KEY` esgotada.

## Comece em 1 clique

Clique duplo em **`Freefall Voice.cmd`** na raiz do projeto, ou rode no PowerShell:

```powershell
cd C:\Users\binho\OpenBot\Shared\projects\freefall
.\scripts\run-windows.ps1 -Command voice -AllowDrive
```

Isso reinicia um cérebro local limpo na porta `8765` (`freefall serve --config freefall.windows.toml`, ou use `-ReuseBrain` para reaproveitar uma instância já aberta) + o cliente nativo em Rust (`freefall-windows.exe --daemon --live-voice --tts off`) com:

- **Você fala por voz, o Freefall responde silenciosamente na tela (Answer Card)**: por padrão (`-Tts off`, `speak: false`), o Freefall nunca responde por áudio — evitando eco no microfone e interrupções. Toda resposta (`answer` / `say`) aparece em um **cartão escuro de vidro** abaixo da pílula por **45 segundos** (com quebra de linha e limpeza de markdown) e 3 botões interativos sem roubar foco:
  - **`Digitar`**: digita a resposta direto no campo focado do app atual (`answer.insert`).
  - **`Copiar`**: copia o texto para a área de transferência do Windows (`Copiado!`).
  - **`Fechar`** *(ou `Esc`)*: fecha o cartão imediatamente.
  - Se quiser resposta falada via SAPI5 (`pt-BR`), passe `-Tts system` como opção explícita.
- **HUD flutuante estilo Skydive + camada `draw`/Ink**: orb luminoso animado com anel sensível à voz, pílula `Ouvindo •`, botões rápidos de Microfone/Texto/Parar, confirmação interativa com contagem regressiva e suporte a desenhos na tela (`box`, `highlight`, `circle`, `ellipse`, `arrow`, `line`, `step`, `label`, `clear`, `answer`), tudo invisível à captura de tela (`WDA_EXCLUDEFROMCAPTURE`).
- **Múltiplos comandos consecutivos confiáveis**:
  - Heartbeat automático de frame (~900 ms) mesmo em área de trabalho estática (nunca trava esperando frame novo no 2º comando).
  - Pausa breve de estabilização (~350 ms) após `open "App"` para o próximo turno enxergar a janela recém-aberta.
  - `Ctrl+Espaço` (Push-to-Talk) pausa o modo Live só enquanto você segura e retoma a escuta contínua automaticamente ao soltar.
  - Recuperação automática do indicador para `Ouvindo` após erros transitórios ou esbarrões no mouse.
- **Ícone na bandeja do sistema (System Tray)** para alternar microfone, abrir barra de texto, trocar modo (`Drive`, `Guia`, `Dry-Run`) ou encerrar.
- **Voz 100% offline na RTX 3080**: `faster-whisper` (`local-whisper:small`, ~104 ms em `cuda/float16`, português nativo, zero chave de API, fallback automático para CPU `int8`).
- **Comandos instantâneos em português (~1 ms, zero IA)**: `abre o chrome`, `abre o bloco de notas`, `abre downloads`, `rola pra baixo`, `rola pra cima`, `dá zoom`, `tira zoom`, `nova aba`, `fecha aba`, `próxima aba`, `aba anterior`, `volta`, `avança`, `atualiza`, `copia`, `cola`, `desfaz`, `refaz`, `seleciona tudo`, `apaga`, `dá enter`, `clica aqui`, `clique duplo`, `botão direito`, `digita ...`, `continua rolando`, `para`/`cancela`.
- **Cérebro zero-key (`claude-cli:haiku`)** + memória de histórico (`TASK_HISTORY`) + **AX Fast Path**. Também compatível em 1 linha com `ollama:qwen2.5vl:7b`, `gemini:gemini-4-hydrogen`, `gemini-live:gemini-4-live`, `openrouter:...` ou `fake:demo`.

## Atalhos globais de voz e segurança

| Atalho | Ação |
|---|---|
| `Ctrl + Shift + Espaço` | Liga / pausa a escuta contínua hands-free (modo Live estilo Skydive) |
| `Ctrl + Espaço` *(segurar)* | Push-to-talk (fala enquanto segura e executa ao soltar; retoma Live automaticamente) |
| `Ctrl + Alt + Espaço` | Abre / fecha a barra rápida de texto flutuante (alternância imediata voz ↔ texto) |
| `Esc` *(1 vez)* | Fecha o Answer Card, limpa anotações `draw`/Ink na tela e silencia fala se ativa |
| `Esc` *(2 vezes em < 1 s)* | **Freio de emergência global**: interrompe qualquer tarefa, solta teclas/botões e pausa o microfone |
| *Mexer o mouse / teclar* | Devolve o controle imediatamente ao usuário durante ações em Drive mode e volta a ouvir em seguida |
| *Falar "para" / "cancela"* | Barge-in por voz: cancela a tarefa em andamento sem chamar a IA |
| *Falar "sim" / "não"* | Responde confirmações de ações sensíveis (enviar, apagar, pagar) por voz |

## Modos disponíveis

```powershell
# Controle completo por voz com respostas escritas na tela (padrão silencioso)
.\scripts\run-windows.ps1 -Command voice -Mode drive -AllowDrive

# Opt-in para voz falada via SAPI5 (pt-BR / en-US)
.\scripts\run-windows.ps1 -Command voice -Mode drive -AllowDrive -Tts system

# Modo Guia (apenas responde no Answer Card e desenha setas/Ink na tela — nunca clica)
.\scripts\run-windows.ps1 -Command voice -Mode guide

# Modo teste seguro (mostra e planeja tudo sem clicar)
.\scripts\run-windows.ps1 -Command voice -Mode dry-run

# Modo daemon para controle via OpenBot (agente Freefall Piloto em Gemini 4 Hydrogen low)
.\scripts\run-windows.ps1 -Command daemon -Mode drive -AllowDrive
```

## Trocar de modelo / provedor

Edite `provider`, `stt` ou `live_provider` em [freefall.windows.toml](freefall.windows.toml), ou passe direto na linha de comando:

```powershell
# Usar Ollama local na RTX 3080 (100% offline):
.\scripts\run-windows.ps1 -Command voice -AllowDrive -Provider ollama:qwen2.5vl:7b

# Usar Gemini 4 Hydrogen (quando a chave tiver cota):
.\scripts\run-windows.ps1 -Command voice -AllowDrive -Provider gemini:gemini-4-hydrogen

# Usar apenas comandos instantâneos (~1 ms, sem IA):
.\scripts\run-windows.ps1 -Command voice -AllowDrive -Provider fake:demo
```

## Servidor MCP e agente OpenBot (`Freefall Piloto — Hydrogen low`)

O servidor MCP `freefall` (`freefall mcp --config freefall.windows.toml`) conecta-se automaticamente ao `freefall-windows.exe --daemon` rodando em segundo plano pelo canal de controle local Windows e expõe:

- `freefall_observe` (captura WGC 16 ms + estado da sessão)
- `freefall_act` (cliques, atalhos, digitação, `open`, `scroll` via `SendInput` / UI Automation)
- `freefall_run_task`, `freefall_task_status`, `freefall_tasks`, `freefall_stop`
- `freefall_draw_ink` (círculos, setas, retângulos, destaques e rótulos na tela)
- `freefall_say` (exibe resposta no Answer Card do HUD — e fala se `-Tts system`)
- `freefall_decide`, `freefall_point`, `freefall_set_mode`

Com o agente dedicado **Freefall Piloto** (`Gemini 4 Hydrogen`, esforço `low`) no OpenBot, você também pode mandar comandos pelo chat, WhatsApp ou Discord com latência mínima.

## Build e verificação

```powershell
# Compilar binário release para dist\freefall-windows.exe
.\scripts\run-windows.ps1 -Command build

# Rodar suíte completa (pytest + cargo test + clippy + fixture UIA)
.\scripts\verify-windows.ps1 -BuildRelease
```
