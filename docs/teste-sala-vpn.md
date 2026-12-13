# Como testar a sala por VPN

Use os pacotes de teste H.264 abaixo, um para cada sistema. O caminho automatizado é em loopback no macOS; este roteiro verifica o que só dá para saber em máquinas separadas.

Para o teste em Mac com Apple Silicon, abra `e2e-artifacts/goDrinking-VPN-teste-macOS-arm64.app` ou use o `.zip` de mesmo nome para copiar o pacote aos outros Macs. Ele inclui o helper de vídeo, tem apenas assinatura ad hoc e não foi publicado nem notarizado. Este pacote usa H.264 e não habilita gamepads remotos.

No Windows x64, extraia `e2e-artifacts/goDrinking-VPN-teste-Windows-x64-v2.zip` numa pasta nova e abra `goDrinking.exe`. Mantenha `golive-video.exe` na mesma pasta. A v2 corrige a validação do adaptador no Windows; foi compilada no Mac e verificada, mas ainda não foi executada no Windows. Com duas pessoas, basta uma criar a sala, compartilhar e a outra assistir; depois invertam quem transmite. O roteiro de três participantes abaixo testa também o caso em que o criador só hospeda a sinalização.

1. Conecte os computadores à mesma rede ZeroTier, Hamachi ou equivalente. Cada computador precisa de um IPv4 próprio e alcançável nessa rede. Não encaminhe portas no roteador nem desative o firewall para testar.
2. No computador **A**, abra **P2P direto**. Em **Adaptador IPv4 de VPN**, selecione o IP atribuído pela VPN, não o IP do Wi‑Fi nem `127.0.0.1`. Crie a sala e use **Copiar convite**. Envie o convite diretamente a B e C; envie a senha separadamente.
3. Nos computadores **B** e **C**, abra **P2P direto → Entrar com convite**. Cole o convite e informe a senha. Antes da entrada válida, teste uma senha incorreta: o app deve mostrar erro e permanecer na tela de entrada.
4. Deixe A na sala sem transmitir. Compartilhe uma tela ou janela em B; em C, assista a B. C deve ver vídeo. Se houver um quarto computador, assista de dois convidados ao mesmo tempo; pare um deles e confirme que o outro continua recebendo.
5. Para verificar que o app não volta à internet fora da VPN, mantenha A e B conectados à sala e desligue apenas a VPN em C. C deve perder a conexão, não continuar recebendo vídeo pelo Wi‑Fi. Reconecte a VPN e entre novamente com o convite.
6. Enquanto C estiver assistindo a B, feche a sala em A. O esperado é a sala terminar para B e C e a transmissão parar, sem promover outro participante a administrador. Um novo teste deve começar com outro convite.

Se falhar, anote **qual etapa**, sistema operacional, nome da VPN e o erro exibido. Não envie senha, convite completo, captura com dados pessoais ou arquivos de log sem revisar o conteúdo. Compatibilidade com redes roteadas, isolamento entre clientes e execução nativa no Windows precisam de teste próprio. A VPN também pode retransmitir o tráfego por infraestrutura do fornecedor; isso não significa que o computador A retransmitiu o vídeo.

## Entrada por IP com código de verificação

Use esta opção se a build mostrar **Entrar por IP**. Quem hospeda precisa de uma build que mostre o código de verificação na sala.

- [Mac Apple Silicon](../e2e-artifacts/goDrinking-VPN-IP-PyroWave-teste-macOS-arm64.zip)
- [Windows x64](../e2e-artifacts/goDrinking-VPN-IP-teste-Windows-x64.zip) — extraia numa pasta nova e mantenha os dois `.exe` juntos. A build foi verificada no Mac, mas ainda não foi executada no Windows.

1. Quem criou a sala copia o endereço (`IPv4:porta`) com **Copiar endereço**. Informe o código de 12 caracteres por um canal confiável, por exemplo numa chamada. A senha continua separada.
2. Quem entra escolhe **P2P direto → Entrar por IP** e preenche endereço, código e senha. A porta padrão é `18790`; se a sala exibir outra, inclua-a no endereço.
3. Para conferir a verificação, tente primeiro um código com um caractere trocado. O app deve recusar a conexão. Com o código certo e a senha certa, entre, compartilhe com **H.264** e teste vídeo nos dois sentidos.

O código identifica a sala atual e muda se outra sala for criada. O convite longo continua sendo uma alternativa. Esta opção não busca salas automaticamente na rede.
