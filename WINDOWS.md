# Freefall Windows (Ultra-Low-Latency Fork)

Fork de [walidboulanouar/freefall](https://github.com/walidboulanouar/freefall) adaptado para **Windows 10/11** com foco em **ultra-baixa latência**, integrando os principais PRs abertos de Windows e performance da comunidade mais recursos nativos Windows que ainda não existiam no upstream.

## O que esta versão adiciona ao Windows

### Cliente nativo Windows em Rust (`clients/windows`)
- **Captura nativa via `Windows.Graphics.Capture` + D3D11 + WIC JPEG** (`#88`): captura de tela cheia (~15–22 ms) e modo Privado por janela (~2 ms) sem capturar outras janelas por cima, sem adicionar crates extras (`Cargo.lock` travado).
- **UI Automation sem mover o mouse** (`uia_win.rs`): lê apenas a árvore do app alvo (ignorando campos de senha) e executa `Invoke`, `Toggle`, `SelectionItem`, `ExpandCollapse`, `Value` e `SetFocus` em segundo plano.
- **Drive mode real com `SendInput`** (`input_win.rs`): mouse absoluto em espaço virtual multi-monitor, rolagem, atalhos de teclado com resolução de layout (`VkKeyScanExW`), digitação UTF-16 Unicode (sem mexer no clipboard), recusa se o usuário estiver segurando modificador e soltura automática de teclas/botões em `release_all()` e `Drop`.
- **Kill switch global e user takeover** (`hook_win.rs`): hooks Win32 listen-only (`WH_KEYBOARD_LL` + `WH_MOUSE_LL`) com `dwExtraInfo = 0x05C7_D1FE`. Pressionar **Esc duas vezes em 1 segundo** de qualquer janela interrompe tudo imediatamente; mexer no mouse/teclado em Drive mode devolve o controle ao usuário.
- **Comando `open` nativo** (`open.rs` + `input_win.rs`): abre apps conhecidos (`Notepad`, `Chrome`, `VS Code`, `Terminal`, `Settings`, etc.), pastas do usuário (`Downloads`, `Documents`, etc.) e URLs `http(s)` seguras via `ShellExecuteW` (recusa `file:`, `javascript:`, credenciais e metacaracteres).
- **Polling adaptativo com gate de mudança de frame** (`capture_win.rs` + `runner.rs`): captura imediata pós-ação e polling configurável (`--frame-interval-ms 100`, padrão 100 ms) que não re-lê a GPU nem re-codifica JPEG quando a tela não mudou.
- **Fala local via Windows SAPI** (`#242`, `--tts system|off`), paridade total do parser de comandos (`#178`) e códigos de saída corretos (`#294`).

### Otimizações de latência no cérebro Python (`src/freefall`)
- **AX Fast Path sem visão (`#65`)**: tenta um turno só-texto sobre a tabela UI Automation (`#N`) antes de enviar screenshot (~240 ms vs 0,8–3 s).
- **Gemini 4 com `thinkingLevel: "low"` e Live API corrigida (`#179`)**: evita o raciocínio `high` padrão que travava `gemini-4-hydrogen`, `gemini-4-neon` e `gemini-3.8-flash`, e corrige `NON_BLOCKING` / áudio 16 kHz / `toolCallCancellation` no `gemini-4-live`.
- **OpenRouter por throughput + `stale()` tolerante a JPEG + comandos instantâneos Windows (`#181`, `#221`, `#280`)**: roteamento `sort: throughput`, menos falsos `stale_target` e comandos instantâneos (~1 ms, zero chamada de IA) adaptados para `Ctrl`/`Alt` no Windows (`zoom in/out`, `new tab`, `close tab`, `close window`, `go back/forward`, `refresh`, `copy/paste/undo/redo/select all`).
- **Ranking e recorte de elementos UIA (`#187`)**: mantém apenas os 40 elementos mais relevantes para a tarefa (`element_budget = 40`), reduzindo tokens e TTFT.
- **Agendador de frames frescos no modo Live (`#285`)**: reduz pela metade a idade mediana dos frames enviados ao modelo Live.
- **Live local com KV-cache especulativo (`#202`) e streaming ASR via WebSocket (`#183`)**: pré-codifica a tela no `VAD(start)` em VLMs locais e faz streaming incremental de áudio (Deepgram ou servidor local Sherpa-ONNX / WhisperLiveKit).
- **Compatibilidade Windows completa (`#185`, `#191`, `#205`, `#215`, `#243`, `#249`, `#273`, `#278`, `#281`, `#283`, `#286`, `#290`, `#291`, `#299`)**: precisão exata de pixels no `SendInput` Python, leitura de configs UTF-8 BOM gerados pelo PowerShell e suíte de testes 100% verde no Windows.

## Instalação rápida no Windows

Pré-requisitos: Windows 10 (1903+) ou Windows 11, Rust (`rustup`), `uv` ou Python 3.12+.

```powershell
# 1. Ambiente Python
uv venv --python 3.12 .venv
uv pip install --python .venv\Scripts\python.exe -e ".[dev,voice]"

# 2. Compilar cliente nativo Windows (use caminho curto no CARGO_TARGET_DIR)
$env:CARGO_TARGET_DIR = "C:\ft"
cargo build --locked --release --manifest-path clients\Cargo.toml -p freefall-windows

# 3. Verificar tudo (pytest + cargo test + fixture UIA)
.\scripts\verify-windows.ps1 -BuildRelease
```

## Como usar

```powershell
# Diagnóstico do ambiente
.\scripts\run-windows.ps1 -Command doctor

# Listar janelas e árvore UI Automation (read-only)
.\scripts\run-windows.ps1 -Command windows
.\scripts\run-windows.ps1 -Command elements -Private notepad

# Testar captura WGC real (tela cheia ou janela privada)
.\scripts\run-windows.ps1 -Command snap -Out screen.jpg
.\scripts\run-windows.ps1 -Command snap -Private notepad -Out notepad.jpg

# Terminal 1: iniciar o cérebro com o preset de ultra-baixa latência
$env:GEMINI_API_KEY = "sua-chave"
.\scripts\run-windows.ps1 -Command brain

# Terminal 2: conectar o cliente Windows
# Dry-run (padrão seguro — planeja sem clicar):
.\scripts\run-windows.ps1 -Command client -Mode dry-run -Text "scroll down"

# Background (atua via UI Automation sem mover seu mouse):
.\scripts\run-windows.ps1 -Command client -Mode background -Private notepad -Text "type hello"

# Drive mode (mouse e teclado reais — exige --allow-drive e hooks Esc duplo ativos):
.\scripts\run-windows.ps1 -Command client -Mode drive -AllowDrive -FrameIntervalMs 80 -Text "open notepad"
```

## Uso como servidor MCP (OpenBot / Claude / Codex / Cursor)

```powershell
.\scripts\run-windows.ps1 -Command mcp
```

O servidor MCP expõe `freefall_observe`, `freefall_run_task`, `freefall_act`, `freefall_decide`, `freefall_point`, `freefall_stop` e `freefall_set_mode` sobre stdio, pronto para ser controlado por um agente rápido (como **Gemini 4 Hydrogen** no OpenBot).
