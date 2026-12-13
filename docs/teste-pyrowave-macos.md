# Como testar o PyroWave no Mac

Para a versão 0.7.23 com perfis, consulte o [roteiro de desktop](teste-desktop-0.7.23.md). Os pacotes abaixo são testes anteriores.

Este teste usa a build experimental `goDrinking-PyroWave-teste-macOS-arm64.zip` em **todos** os Macs Apple Silicon participantes. O ZIP da sala VPN com H.264 não inclui o PyroWave. A build experimental é local, sem notarização.

1. Siga os passos de conexão, criação e entrada do [roteiro da sala VPN](teste-sala-vpn.md). Para testar que o criador não precisa transmitir, use três Macs: A cria a sala, B transmite e C assiste.
2. Em B, abra **Compartilhar tela**, marque **PyroWave experimental** e clique em **Iniciar teste PyroWave**. Não é preciso escolher uma tela ou janela.
3. Em C, assista a B. A janela de vídeo deve mostrar um padrão animado de teste em 640×360, sem som. Pare de assistir e volte; depois encerre a sala em A e confirme que o vídeo para.

Este pacote testa um espectador por transmissão PyroWave. Não testa captura de tela, áudio, desempenho, gamepad nem interoperabilidade com Windows. Se falhar, anote a etapa, modelo do Mac, versão do macOS e erro exibido. Não compartilhe o convite completo, a senha ou logs sem revisar.

## Build separada com captura de tela e janela

Este roteiro extra vale só para a build identificada no nome do arquivo como **captura**, não para o ZIP do padrão de teste. Use a mesma build em todos os Macs.

1. Na sala VPN, abra **Compartilhar tela**, escolha uma tela ou janela e marque **PyroWave experimental**. Se o macOS pedir permissão, conceda acesso somente no Mac que transmite. Para o teste, prefira uma janela sem dados pessoais.
2. No outro Mac, abra a transmissão. Mova algo na janela. Confirme que o movimento aparece no outro lado e que a imagem não fica esticada. Fontes que não preenchem o quadro de 640×360 têm bordas pretas. O teste não tem áudio e aceita um espectador.
3. Pare de assistir. Para compartilhar a tela de novo, o transmissor deve parar o compartilhamento anterior, se ainda aparecer ativo, e iniciar outro. O espectador não pode reabrir a captura sozinho.
4. Encerre a sala enquanto o vídeo estiver visível e confirme que a transmissão para.

## Build separada com seletor de codec, resolução e FPS

Para o teste de perfis, os dois Macs precisam usar a build identificada no nome do arquivo como **perfis**. Na janela **Compartilhar tela**, escolha uma tela ou janela e, em **Codec de vídeo**, troque **H.264** por **PyroWave**. Escolha 640×360 ou 960×540 e 15 ou 30 fps. Quem assiste não precisa escolher o codec. Para mudar de perfil, encerre e inicie outro compartilhamento.

Teste primeiro 640×360 a 30 fps e depois 960×540 a 15 fps. Confira se o movimento aparece no outro Mac e se a imagem mantém a proporção. Os FPS são metas, não desempenho medido. O modo PyroWave ainda é experimental, sem som, com um espectador e sem suporte validado para Windows. Para testar com o Windows, **use H.264**.
