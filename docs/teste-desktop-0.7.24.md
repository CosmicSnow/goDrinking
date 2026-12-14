# goDrinking 0.7.24 · Play Together

Use o pacote **macOS arm64** no Mac com Apple Silicon e **Windows x64 Vulkan** no PC. Extraia o ZIP inteiro antes de abrir o goDrinking. Mantenha `libpyrowave-shared-1.dll` ao lado de `goDrinking.exe`. O Windows precisa de driver gráfico com Vulkan para PyroWave e do [Visual C++ Redistributable x64](https://aka.ms/vs/17/release/vc_redist.x64.exe) se faltarem `VCRUNTIME140` ou `MSVCP140`. A compilação cruzada usa SSE4.1.

## Escolha o perfil

- **PyroWave → Jogos**: 540p a 30 fps, até 35,4 Mbps de vídeo, mais o tráfego da rede. Para uma rede mais limitada, use **Equilibrado** (360p a 30 fps). Requer PyroWave nas duas pontas, em sala direta. Nesta versão aceita uma tela ou janela, um espectador e não envia áudio. O perfil é fixo até parar de compartilhar.
- **H.264 → Jogos**: 720p a 60 fps e 5 Mbps. **Jogos Full HD**: 1080p a 60 fps e 10 Mbps. Use **Equilibrado** para conversas e **Econômico** para conexões lentas. Em **Ajustes avançados**, personalize a resolução, a taxa de quadros e o bitrate.

As taxas são metas. Menor tempo de codificação não garante menor atraso do controle até a tela. Compare os dois codecs na mesma rede.

## Receber o controle no Mac

1. Entre numa [sala direta](teste-sala-vpn.md), escolha o que transmitir e clique em **Compartilhar**. Só o Mac que recebe controles precisa do OpenJoystickDriver. O Windows deste pacote envia controles como espectador.
2. Se aparecer **Play Together · Configurar controle no Mac**, use **Baixar OpenJoystickDriver 0.8.0**. Abra o DMG oficial, arraste o aplicativo para **Aplicativos**, abra-o e siga as instruções do macOS. Volte ao goDrinking e clique em **Verificar instalação**. A verificação procura o app em `/Applications`; o serviço é conferido ao abrir o painel.
3. Abra **Play Together** antes de o jogador começar a assistir. Se o serviço não estiver disponível, abra o OpenJoystickDriver, inicie o serviço e clique em **Atualizar espectadores**. Não é preciso gerar tokens. Se o jogador já estava assistindo, ele precisa sair da transmissão e voltar. Se a fonte PyroWave tiver encerrado, reinicie o compartilhamento primeiro.
4. No PC ou Mac do espectador, assista ao vídeo, pressione um botão do controle físico e clique em **Enviar controle**. Mantenha o goDrinking em foco. No Mac, atualize os espectadores e autorize o jogador. Se o pedido expirar, repita o envio.
5. Confira o dispositivo em **Ajustes do Sistema → Controles de Jogos**, teste os botões no jogo e depois clique em **Remover**. O dispositivo deve desaparecer. Um jogo pode ter regras próprias de compatibilidade.

## Diagnóstico opcional do pacote Windows Vulkan

Na pasta extraída, abra o PowerShell. O programa abaixo testa a GPU sem iniciar uma sala, depois tenta decodificar um quadro produzido pelo Metal no Mac:

```powershell
.\pyrowave-i420-fixtures.exe proof
.\pyrowave-i420-fixtures.exe verify .\tests\mac-metal.glvpw
```

Procure `PROOF_PASS` no primeiro comando e a confirmação de decodificação no segundo. Para testar o sentido inverso, execute `.\pyrowave-i420-fixtures.exe export .\tests\windows.glvpw` e valide o arquivo no Mac conforme o [roteiro de interoperabilidade](../scripts/pyrowave/interop/README.md). Isso testa o codec; a sessão com dois computadores ainda precisa ser exercitada.

## Verificação no Mac de desenvolvimento

Com as variáveis Metal do [teste de sala](../app/tests/pyrowave_room.rs) configuradas, o serviço do OpenJoystickDriver ativo e nenhum outro controle sendo conectado, execute em `app/`:

```sh
cargo test --locked --features pyrowave-experimental,gamepad-diagnostics,gamepad-ojd --test private_gamepad_room macos_remote_neutral_pad_appears_and_disappears -- --ignored
```

O teste transmite vídeo sintético por WebRTC local, primeiro H.264 e depois PyroWave, e compara a quantidade de dispositivos HID `045e:0b13` antes, durante e depois da autorização. Só envia estado neutro.
