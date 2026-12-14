# Testar o goDrinking 0.7.23 no Windows e no Mac

Para a versão com controle remoto via PyroWave, consulte o [roteiro 0.7.24](teste-desktop-0.7.24.md).

Para jogar com o controle do espectador, use **H.264 em sala direta**. O Mac que compartilha a tela recebe o controle. O criador da sala pode ser outra pessoa. Para o teste de PyroWave, use duas builds com o codec habilitado.

## Controle do Windows ou Mac no Mac

1. No Mac que transmite, instale o [OpenJoystickDriver 0.8.0](https://gitlab.com/xte/openjoystickdriver/OpenJoystickDriver/-/releases/0.8.0) em `/Applications` e abra-o. Confira as permissões e o estado do serviço no app. Só o transmissor precisa do OJD. O goDrinking usa o comando local [`virtual feed`](https://gitlab.com/xte/openjoystickdriver/OpenJoystickDriver/-/wikis/Command-Reference#virtual); não precisa habilitar o endpoint, gerar tokens ou instalar uma extensão USB para o controle remoto.
2. Entre na [sala direta](teste-sala-vpn.md). Compartilhe uma tela ou janela com **H.264** e abra **Play Together** antes de o espectador começar a assistir. Se já estiver assistindo, ele deve parar e voltar a assistir para negociar o canal de controle.
3. No computador do espectador, conecte o controle, assista à transmissão e pressione um botão com a janela principal do goDrinking em foco. Clique em **Enviar controle para …**. A janela deve ficar em foco. O envio só começa com uma autorização válida.
4. No Mac, em **Play Together**, clique em **Atualizar espectadores** e autorize essa pessoa em até 45 segundos. Se a conexão ainda estiver pendente, atualize quando o vídeo estiver visível. A autorização sem nenhum pacote de entrada expira em 5 segundos.
5. Confira em **Ajustes do Sistema → Controles de Jogos** se apareceu um controle. Abra o jogo, teste os dois analógicos, gatilhos e direcional. O perfil escolhido é `game-controller-compatible`. Um jogo que usa SDL com um driver próprio pode não aceitar esse perfil mesmo quando o macOS o reconhece.
6. Clique em **Remover** e veja se o dispositivo desaparece. O espectador também pode interromper o envio, desconectar o controle ou sair da janela. A perda de entrada por 2 segundos encerra a autorização; para tentar novamente, volte a assistir e autorize de novo.

O estado “Autorizado” confirma a permissão, não a enumeração pelo sistema. Para verificar a criação e remoção no Mac com OJD ativo, rode em `app/`:

```sh
cargo test --locked --features gamepad-diagnostics,gamepad-ojd --test private_gamepad_room macos_remote_neutral_pad_appears_and_disappears -- --ignored
```

O teste abre uma sala local H.264, envia somente o estado neutro e confere pelo `hidutil` a variação na quantidade de dispositivos `045e:0b13` antes da autorização, durante o envio e após revogar. Não conecte outro controle durante o teste. Esse teste não substitui a confirmação dentro do jogo.

## Vídeo

- **H.264:** captura pelo ScreenCaptureKit no Mac ou DXGI/WGC no Windows. No caminho de CPU, a conversão grava Y/U/V diretamente no buffer do codificador. No Mac, quando disponível, o caminho de GPU retém o buffer para o VideoToolbox. O WebRTC envia a mídia entre os participantes. O servidor de sala só sinaliza.
- **PyroWave:** experimental, sem áudio, um espectador, sem canal de controle. É um teste separado. O adaptador usa Metal no Mac e Vulkan no Windows, com buffers I420 em CPU. O vídeo é intraquadro; o receptor apresenta o quadro mais recente sem consultar a fila a cada 20 ms. Para esta versão use uma rede rápida e estável. Com o limite de 144 KiB por quadro a 30 fps, o vídeo pode chegar a 35,4 Mbit/s antes dos cabeçalhos.
- Inicie com 640×360 a 15 fps, passe para 30 fps e então teste 960×540. Movimente uma janela com texto, confirme proporção e cores e encerre a transmissão. Para assistir novamente à captura, reinicie o compartilhamento no transmissor. Compare H.264 na mesma rede. Perfis são metas, não medições.

## Builds para teste

No Mac Apple Silicon, a partir da raiz, com dependências do projeto disponíveis e checkout limpo do [PyroWave](https://github.com/Themaister/pyrowave) em `a32b05e03d70826b19d4d11ff74fe166ed74371b`:

```sh
bash scripts/build-local-pyrowave-macos.sh /caminho/absoluto/pyrowave
```

O pacote local inclui Metal e o suporte ao OJD, mas não redistribui o OJD. A assinatura local não é notarizada.

No Windows x64, com MSVC, rode `npm ci` e `npm run build` em `app/web/`. Depois, em `app/`, para assistir e enviar controle sem instalar driver local:

```powershell
$env:CMAKE_POLICY_VERSION_MINIMUM = '3.5'
cargo build --release --locked --bins --features tauri/custom-protocol,video-helper-bin,gamepad-transport
python ../scripts/check-windows-gui.py target/release/goDrinking.exe target/release/golive-video.exe
```

Mantenha os dois executáveis juntos. Para a compilação cruzada de teste em Mac com `cargo-xwin` e LLVM, use `CL='/FIintrin.h /clang:-msse4.1' CMAKE_POLICY_VERSION_MINIMUM=3.5 cargo xwin build --release --locked --target x86_64-pc-windows-msvc --features tauri/custom-protocol,video-helper-bin,gamepad-transport --bins`. Essa variante requer CPU com SSE4.1.

### Windows com PyroWave

O ZIP Windows H.264 não contém PyroWave. Para gerar a variante Vulkan, execute primeiro os [testes nativos](../scripts/pyrowave/windows/README.md). Com a biblioteca e a DLL da mesma compilação aprovada, em `app/` no Windows:

```powershell
$env:PYROWAVE_WINDOWS_SOURCE = 'D:\src\pyrowave'
$env:PYROWAVE_WINDOWS_VULKAN_INCLUDE_DIR = "$env:VULKAN_SDK\Include"
$env:PYROWAVE_WINDOWS_LIB = 'D:\build\Release\libpyrowave-shared.lib'
$env:PYROWAVE_WINDOWS_DLL = 'D:\build\Release\libpyrowave-shared-1.dll'
$env:PATH = "$(Split-Path $env:PYROWAVE_WINDOWS_DLL);$env:PATH"
cargo test --release --locked --test pyrowave_room --features pyrowave-experimental
cargo build --release --locked --bins --features tauri/custom-protocol,video-helper-bin,gamepad-transport,pyrowave-experimental
Copy-Item $env:PYROWAVE_WINDOWS_DLL target/release/
Copy-Item "$env:PYROWAVE_WINDOWS_SOURCE\LICENSE" target/release/PyroWave-LICENSE.txt
python ../scripts/check-windows-gui.py target/release/goDrinking.exe target/release/golive-video.exe
```

Teste os [arquivos de interoperabilidade](../scripts/pyrowave/interop/README.md) nos dois sentidos antes de concluir que o par de GPUs funciona junto. Não há troca automática de codec quando o outro participante não possui o backend.
