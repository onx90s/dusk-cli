# Ditado local no Dusk

Em uma build com `voice`, abra `/settings` e ative **Voice dictation**. A opção inicia desligada em cada janela da CLI e não é salva em `settings.json`. O Dusk usa a entrada padrão do sistema e mostra o dispositivo aberto na linha `Mic`. Diga **“OK Dusk”**, espere o indicador de gravação e fale em português. Depois da pausa, o texto aparece no campo de mensagem. Revise-o e pressione Enter para enviar. O ditado nunca envia uma mensagem por conta própria. Desativar a opção, mudar de sessão ou sair encerra a captura. Se o sistema invalidar o dispositivo, o Dusk tenta reabrir a mesma entrada até três vezes, sem trocar silenciosamente de microfone. O indicador mostra a reconexão.

O processamento do áudio é local, na CPU. O detector leve de palavra-chave fica ativo enquanto a opção está ligada. O Whisper Tiny só é carregado durante a transcrição; não há gravação em disco nem envio de áudio ao provedor. A precisão varia com a pronúncia, o microfone e o ruído. O Dusk descarta resultados atrasados de uma sessão anterior ou quando outro campo estiver aberto.

## Build e modelos

Para Linux GNU, instale as bibliotecas de desenvolvimento do ALSA. No Windows, use a toolchain MSVC e a entrada WASAPI do sistema. A feature não é padrão e não é incluída automaticamente nas releases Linux musl.

```sh
cargo build --release --locked -p pi-coding-agent --bin dusk --features onx-native,voice
```

Use os arquivos abaixo, sob `<diretório do agente>/voice/`. A CLI não baixa modelos na inicialização. Os caminhos dos arquivos devem ser Unicode.

| Subdiretório | Pacote de origem | Arquivos usados |
| --- | --- | --- |
| `wake/` | [Zipformer KWS zh-en 3M](https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-zh-en-3M-2025-12-20.tar.bz2) | `encoder-epoch-13-avg-2-chunk-8-left-64.int8.onnx`, `decoder-epoch-13-avg-2-chunk-8-left-64.onnx`, `joiner-epoch-13-avg-2-chunk-8-left-64.int8.onnx`, `tokens.txt` |
| `whisper/` | [Whisper Tiny multilíngue em ONNX](https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-whisper-tiny.tar.bz2) | `tiny-encoder.int8.onnx`, `tiny-decoder.int8.onnx`, `tiny-tokens.txt` |

SHA-256 dos pacotes testados, respectivamente: `68447f4fbc67e70eee3a93961f36e81e98f47aef73ce7e7ca00885c6cd3616a6` (publicado pelo GitHub) e `c46116994e539aa165266d96b325252728429c12535eb9d8b6a2b10f129e66b1` (medido no download). Os arquivos selecionados ocupam cerca de 105 MiB em disco.

A dependência Sherpa-ONNX pode baixar binários durante o build. Para um build sem download pelo script da dependência, use [`SHERPA_ONNX_LIB_DIR` ou `SHERPA_ONNX_ARCHIVE_DIR`](https://docs.rs/sherpa-onnx/2.0.3/sherpa_onnx/#setup) com os artefatos verificados e disponíveis localmente.
