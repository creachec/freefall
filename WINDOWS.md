# Freefall Windows — Controle do PC por Voz (Estilo Skydive)

Fork de [walidboulanouar/freefall](https://github.com/walidboulanouar/freefall) adaptado para **Windows 10/11** com experiência completa de **controle do computador falando pelo microfone** (inspirada no Skydive), foco em **ultra-baixa latência** e operação sem depender de chave `GEMINI_API_KEY` esgotada.

## Comece em 1 clique

Clique duplo em **`Freefall Voice.cmd`** na raiz do projeto, ou rode no PowerShell:

```powershell
cd C:\Users\binho\OpenBot\Shared\projects\freefall
.\scripts\run-windows.ps1 -Command voice -AllowDrive
```

Isso inicia automaticamente o cérebro local (`freefall serve --config freefall.windows.toml`) + o cliente nativo em Rust (`freefall-windows.exe --daemon --live-voice`) com:

- **HUD flutuante estilo Skydive** no topo da tela (orb luminoso animado com anel sensível à voz, pill `Ouvindo •`, botões rápidos de Microfone/Texto/Parar, bolha de transcrição/resposta, pill interativo de confirmação com contagem regressiva e camada **Ink** para círculos/setas/destaques), invisível à captura de tela (`WDA_EXCLUDEFROMCAPTURE`).
- **Ícone na bandeja do sistema (System Tray)** para alternar microfone, abrir barra de texto, trocar modo (`Drive`, `Guia`, `Dry-Run`) ou encerrar.
- **Voz 100% offline na RTX 3080**: `faster-whisper` (`local-whisper:small`, ~104 ms em `cuda/float16`, português nativo, zero chave de API, fallback automático para CPU `int8`).
- **Comandos instantâneos em português (~1 ms, zero IA)**: `abre o chrome`, `abre o bloco de notas`, `abre downloads`, `rola pra baixo`, `rola pra cima`, `dá zoom`, `tira zoom`, `nova aba`, `fecha aba`, `próxima aba`, `aba anterior`, `volta`, `avança`, `atualiza`, `copia`, `cola`, `desfaz`, `refaz`, `seleciona tudo`, `apaga`, `dá enter`, `clica aqui`, `clique duplo`, `botão direito`, `digita ...`, `continua rolando`, `para`/`cancela`.
- **Cérebro zero-key (`claude-cli:haiku`)**: usa seu login local do Claude Code (`claude-haiku-5-5`) travado sem ferramentas externas + worker pré-aquecido + visão `stream-json` + **AX Fast Path** (tenta agir só pelo texto dos botões UIA antes de enviar imagem). Também compatível em 1 linha com `ollama:qwen2.5vl:7b`, `gemini:gemini-4-hydrogen`, `gemini-live:gemini-4-live`, `openrouter:...` ou `fake:demo`.
- **Fala local em português**: Windows SAPI5 seleciona automaticamente **Microsoft Maria Desktop (`pt-BR`)** para respostas em português (e `en-US` para inglês).

## Atalhos globais de voz e segurança

| Atalho | Ação |
|---|---|
| `Ctrl + Shift + Espaço` | Liga / pausa a escuta contínua hands-free (modo Live estilo Skydive) |
| `Ctrl + Espaço` *(segurar)* | Push-to-talk (fala enquanto segura e executa ao soltar na posição do mouse) |
| `Ctrl + Alt + Espaço` | Abre / fecha a barra rápida de texto flutuante (alternância imediata voz ↔ texto) |
| `Esc` *(1 vez)* | Cala a fala (TTS) e limpa anotações Ink na tela imediatamente |
| `Esc` *(2 vezes em < 1 s)* | **Freio de emergência global**: interrompe qualquer tarefa, solta teclas/botões e pausa o microfone |
| *Mexer o mouse / teclar* | Devolve o controle imediatamente ao usuário durante ações em Drive mode |
| *Falar "para" / "cancela"* | Barge-in por voz: cancela a tarefa em andamento sem chamar a IA |
| *Falar "sim" / "não"* | Responde confirmações de ações sensíveis (enviar, apagar, pagar) por voz |

## Modos disponíveis

```powershell
# Controle completo por voz (mouse, teclado, abrir apps e Ink)
.\scripts\run-windows.ps1 -Command voice -Mode drive -AllowDrive

# Modo Guia (apenas responde e desenha círculos/setas Ink na tela — nunca clica)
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
- `freefall_say` (exibe bolha no HUD e fala em português via SAPI5)
- `freefall_decide`, `freefall_point`, `freefall_set_mode`

Com o agente dedicado **Freefall Piloto** (`Gemini 4 Hydrogen`, esforço `low`) no OpenBot, você também pode mandar comandos pelo chat, WhatsApp ou Discord com latência mínima.

## Build e verificação

```powershell
# Compilar binário release para dist\freefall-windows.exe
.\scripts\run-windows.ps1 -Command build

# Rodar suíte completa (pytest + cargo test + clippy + fixture UIA)
.\scripts\verify-windows.ps1 -BuildRelease
```
