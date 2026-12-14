# goDrinking 0.7.25 · Áudio e controle remoto

Extraia o ZIP inteiro. Use **macOS arm64** no Mac com Apple Silicon e **Windows x64 Vulkan** no PC para escolher entre H.264 e PyroWave. Mantenha a DLL ao lado do executável. O pacote **Windows x64 H264** só oferece H.264. Para requisitos e diagnóstico da GPU, veja o [roteiro Vulkan](teste-desktop-0.7.24.md#diagnóstico-opcional-do-pacote-windows-vulkan).

## Compartilhar com áudio

1. Entre em uma [sala direta](teste-sala-vpn.md) e clique em **Compartilhar**. Escolha o codec no topo da janela. H.264 é o padrão. PyroWave exige suporte nos dois computadores, aceita um espectador e requer uma rede rápida.
2. Selecione uma tela ou janela sem webcam e escolha o perfil. Para jogar, experimente **Jogos** (PyroWave 540p30 ou H.264 720p60). Para mudar o perfil PyroWave, pare e reinicie a transmissão.
3. Confira as permissões de captura de tela e áudio. O padrão de teste não envia som. No Mac, mesmo ao compartilhar uma janela, o áudio pode incluir outros aplicativos. Revise **Ignorar Áudio de Apps** na sala.
4. Reproduza um vídeo com som. No espectador, confirme imagem e som, ajuste o volume, silencie e reative. No transmissor, exclua o aplicativo de áudio e depois inclua-o novamente. Ao parar de assistir, o áudio deve cessar.

## Autorizar um controle no Mac

1. Apenas o Mac transmissor precisa do OpenJoystickDriver. Se solicitado, clique em **Baixar OpenJoystickDriver 0.8.0**, abra o DMG, arraste o app para **Aplicativos** e siga as instruções do macOS na primeira abertura. Clique em **Verificar instalação**.
2. Abra **Play Together** antes de o jogador assistir. Use **Atualizar espectadores e status** para conferir o serviço. Se estiver parado, deixe assim: o goDrinking vai iniciá-lo quando você autorizar um jogador.
3. O espectador deve assistir, pressionar um botão do controle, clicar em **Enviar controle** e manter o goDrinking em foco. Se já assistia antes da abertura do painel, reconecte a transmissão. Reinicie o compartilhamento se a captura PyroWave tiver terminado.
4. No Mac, atualize a lista e autorize o jogador. Confira **OpenJoystickDriver em execução** e o novo controle em **Ajustes do Sistema → Controles de Jogos**. Se o serviço não iniciar, abra-o em Aplicativos, confira as permissões e repita a autorização.
5. Teste os botões no jogo enquanto o espectador recebe áudio e vídeo. Clique em **Remover**: o dispositivo deve desaparecer e a transmissão deve continuar. Repita com o outro codec.
