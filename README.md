# snapgroup

Wrapper para [Snapper](http://snapper.io/) que agrupa snapshots de múltiplos subvolumes Btrfs (ex: `/` e `/home`) num único ID lógico — `save`, `restore` e `delete` operam no grupo inteiro de uma vez.

Binário: `snapg`.

## Por que existe

Snapper trata cada config (`root`, `home`, ...) como universos independentes. Se você quer reverter `/` e `/home` juntos pra um ponto coerente no tempo, tem que correr atrás dos números na unha. `snapgroup` resolve isso amarrando os snapshots via `userdata` (`snapgroup-id=<epoch>`) e oferecendo rollback transacional pareado.

## Requisitos

- Btrfs como filesystem raiz
- Snapper instalado e com pelo menos uma config criada (`snapper -c <nome> create-config <path>`)
- Layout de subvolumes "Snapper-style" — ex: `@`, `@home`, com `.snapshots` montado em cada subvol ativo (padrão openSUSE / CachyOS / instaladores Arch modernos)
- Todas as configs Snapper no **mesmo** filesystem Btrfs que `/` (configs em outro Btrfs são rejeitadas por ora)

## Instalação (Arch / pacman)

Build local do PKGBUILD:

```sh
git clone git@github.com:huandney/snapgroup.git
cd snapgroup
makepkg -si
```

## Comandos

| Comando | O que faz |
|---|---|
| `snapg save [descrição]` | Cria snapshot em todas as configs Snapper, agrupado num ID |
| `snapg list` | Lista grupos existentes (mais recente primeiro) e o Regret ativo, se houver |
| `snapg restore` | Restauração interativa via TUI: escolhe um checkpoint **ou** o Regret; Regret pendente desfaz sem comando separado |
| `snapg delete [-y]` | Apaga checkpoints (TUI multi-seleção; `-y` apaga o mais recente sem perguntar) |
| `snapg space` | Mostra o que ocupa o disco (sistema atual, lixeira, backups órfãos, checkpoints não fixos e fixos) e os itens que mais liberam espaço, e recomenda o que apagar: a lixeira, órfãos com mais de 30 dias e não fixos além dos 5 mais novos do `save` e dos 5 do pacman, saves não fixos com mais de 30 dias (menos o último) e o que o snap-pac deixou há mais de 30 dias. Mostra também os outros snapshots do Snapper, que o snapgroup não fez. Enter pergunta direto se apaga os recomendados (começa em "Não", e "Ver a lista" os mostra marcados); `e` abre a lista vazia, para escolher item por item. O que você confirmar é apagado de vez, sem lixeira |
| `snapg pacman [on\|off]` | Escolhe quem faz os checkpoints das transações do pacman: o snapg (`on`) ou o snap-pac (`off`). Sem argumento, mostra o atual |
| `snapg log` | Mostra o que cada checkpoint do pacman instalou, atualizou ou removeu |
| `snapg setup` | Ajustes numa tela só: quem faz os checkpoints do pacman, quantos manter, dias na lixeira e o filtro do restore. Cada mudança é gravada na hora |

Todos os comandos pedem `sudo` automaticamente (re-exec via `sudo` se não for root). Apenas uma instância mutante (`save`/`restore`/`delete`) roda por vez — um lock global (`flock` em `/run/snapgroup.lock`) bloqueia execuções concorrentes.

## Checkpoints do pacman

Com `snapg pacman on`, toda transação do pacman ganha antes um checkpoint do snapg: todas as configs do Snapper no mesmo grupo, como num `snapg save`. Uma execução do `paru`, `yay`, `makepkg -si` ou `cachy-update` (o paru faz um `-Syu` e um `-U` por pacote do AUR; o cachy-update roda `pacman -Syu` e depois o paru) vira um checkpoint só; um `pacman` direto, um por transação. O nome diz o que vem depois do snapshot: `Antes de cachy-update`, `Antes de paru -Syu`, `Antes de pacman -U google-chrome`.

- **Ligar e desligar.** O snap-pac e o snapgroup ficam os dois instalados. `on` desliga os hooks do snap-pac com links para `/dev/null` em `/etc/pacman.d/hooks` e liga o do snapg; `off` faz o inverso. Instalar o snapgroup não muda nada até o `on`, um upgrade mantém a escolha, e desinstalar o snapgroup devolve os checkpoints ao snap-pac.
- **Retenção.** `KEEP_PACMAN` (padrão 20, em `/etc/snapgroup.conf`) é uma fila só dos checkpoints do pacman, separada do `KEEP_GROUPS`. Os além dos 20 mais novos vão para a lixeira (`TRASH_PRUNE_DAYS`). Renomear um deles o fixa. Eles não descartam o Regret.
- **O que cada um fez.** `snapg log` lê o `pacman.log` (no subvolume `@log`, que sobrevive aos restores) e mostra os pacotes de cada checkpoint, separados entre o que veio do repositório e o que foi compilado (AUR).
- **Antes de restaurar.** No seletor, o checkpoint sob o cursor mostra embaixo da lista o que a atualização dele mudou, uma linha por origem (Repositório, AUR); Tab filtra entre Todos, Fixos (os fora da retenção, com nome escolhido, renomeados ou vindos do Regret, que só saem pelo `delete`, de qualquer origem), Saves (os de nome padrão do `snapg save`, que a retenção leva para a lixeira, e o Regret ainda não guardado) e Pacman (os de nome padrão do hook); um checkpoint aparece num só deles, e o Tab pula o recorte que ficaria vazio; `RESTORE_FILTER` escolhe o filtro inicial. Escolhido o ponto, o `restore` compara o banco de pacotes guardado no snapshot do `/` com o do sistema atual e mostra quantos pacotes mudam, os de boot primeiro, e avisa quando o próprio snapgroup voltaria de versão. O `d` lista todos, separados entre Repositório e Compilados (os sem assinatura, que o makepkg gerou), com os pacotes da mesma troca de versão numa linha e só o trecho da versão que muda em destaque.
- **Conferência do boot.** Quando a transação mexe no kernel, no initramfs, no microcode ou no Limine, um hook no fim dela (`zz-snapgroup-boot.hook`) confere os hashes do `limine.conf` contra os arquivos do `/boot`, a mesma checagem do `snapg doctor`, e se cada arquivo citado existe. Um hash que não bate ou um arquivo que sumiu faz o Limine recusar a entrada no próximo boot: o aviso sai antes do reboot, com o arquivo e a sugestão de rodar `snapg doctor`. Ele só lê, não aborta nada e vale com o `snapg pacman` em `on` ou `off`.
- **O hook nunca aborta uma transação.** Se um hook do snap-pac ainda estiver ativo, o snapg recua para não dobrar os snapshots; com uma restauração pendente de reboot ou outro `snapg` aberto (espera até 10 s), a transação segue sem checkpoint e o motivo aparece na saída do pacman.

### Migração do snap-pac

Depois do `snapg pacman on`, os pre/post que o snap-pac já tinha criado continuam no Snapper: o cleanup `number` só apaga o que passa do `NUMBER_LIMIT`, e o snapg ignora snapshots sem grupo. Para listar quantos são:

```sh
for c in $(sudo snapper --csvout list-configs --columns config | tail -n +2); do
  printf '%s: ' "$c"
  sudo snapper -c "$c" --csvout list --columns number,type,cleanup | awk -F, '$2 != "single" && $3 == "number"' | wc -l
done
```

O `snapg space` já recomenda os com mais de 30 dias. Para apagar todos de uma vez (irreversível):

```sh
for c in $(sudo snapper --csvout list-configs --columns config | tail -n +2); do
  sudo snapper -c "$c" --csvout list --columns number,type,cleanup |
    awk -F, '$2 != "single" && $3 == "number" {print $1}' |
    xargs -r sudo snapper -c "$c" delete
done
```

O `/etc/snap-pac.ini` não é tocado: com `snapg pacman off` o snap-pac volta com a mesma configuração.

## Como funciona o `restore` (rollback transacional)

`restore` abre uma TUI com os checkpoints disponíveis e, se existir, o **Regret** (estado anterior à última restauração). Ao restaurar um checkpoint, para cada membro do grupo, em duas fases:

**Fase 1 — preparação (não toca em nada vivo):**
1. Cria cópia writable do snapshot RO (`btrfs subvolume snapshot`) num nome intermediário (`<subvol>.snapgroup_prep`). É a etapa cara (cópia de metadata, propensa a ENOSPC); se falhar, todos os preps são apagados e o sistema vivo fica 100% intocado.

**Fase 2 — commit (só renames, atômico por membro):**
2. Renomeia o subvol ativo → `<subvol>_snapg_regret` (rename é metadata-only; mounts existentes sobrevivem por inode)
3. Renomeia a cópia writable → nome ativo original
4. Move `.snapshots` aninhado de volta pro novo subvol ativo

Se a fase 2 falhar no meio de um grupo, o rollback dos membros já feitos é revertido (automaticamente ou com confirmação). Depois de um restore aplicado, um novo checkpoint só pode ser restaurado após reboot ou revertendo a restauração pendente (selecionando a opção do Regret no próprio menu de restore); isso evita empilhar restaurações sobre um estado pendente.

## O `Regret` (botão de arrependimento)

Cada `restore` arquiva o sistema que você está deixando como `<subvol>_snapg_regret`. Ele aparece na TUI do próximo `restore` como **⟲ Estado Anterior à Restauração** e pode ser restaurado pra desfazer a última restauração. Semântica Highlander: existe **um** Regret por vez — um novo `save` descarta o atual (os checkpoints do pacman não).

Se o Regret representa uma restauração pendente de reboot, selecioná-lo no `snapg restore` desfaz essa restauração por baixo dos panos e apaga o subvol recém-restaurado imediatamente. Se o Regret já foi efetivado por reboot, restaurá-lo troca de volta para o estado anterior e os subvols vivos pré-restauração viram `<subvol>_snapg_discard_<label>` (não dá pra deletar enquanto montados). O cleanup é automático via "serviço fantasma":

1. Após restaurar o Regret, snapg roda `systemctl enable snapg-cleanup.service` no rootfs restaurado.
2. No próximo boot, o systemd executa o serviço, que chama `snapg boot-clean`: apaga todos os `<subvol>_snapg_discard_*` e em seguida roda `systemctl disable snapg-cleanup.service`.
3. O serviço fica inerte de novo até o próximo restore de Regret. Zero overhead em boots normais.

## `/boot` em FAT32 (Limine e afins)

Quando `/boot` está em FAT32 (fora do snapshot Btrfs), kernel e initramfs não viajam com o rollback. Nesse caso o `restore` sincroniza `/boot` com o snapshot restaurado (copia o `vmlinuz`, regenera o initramfs a partir do root restaurado, re-injeta os hashes BLAKE2B no `limine.conf`). Se a sincronização falhar ou ficar dessincronizada, o reboot é **bloqueado** com instrução de recuperação — bootar ali cairia em Emergency Mode.

- **A sincronização não é interrompida no meio.** Enquanto o `/boot` é reescrito, Ctrl-C, `kill` e o fechamento do terminal ficam para depois: um aviso diz que o snapg termina o `/boot` primeiro e só então sai. Desligar, reiniciar e suspender pelo menu ou pela tampa ficam segurados no mesmo intervalo (um inibidor do logind, visível em `systemd-inhibit --list`).
- **Conferência antes do reboot.** Antes de reiniciar (ou de dizer para reiniciar à mão), e depois de o `snapg doctor` sincronizar o `/boot`, o snapg confere o `/boot` contra o root que vai bootar de fato, o `subvol=` da entrada do Limine deste sistema, e não só contra o root que recebeu o sync: kernel e módulos, hashes do `limine.conf` e o `fstab` daquele root. Se algo faria o boot falhar, ele não reinicia e diz o que fazer (`snapg doctor` na maioria dos casos). Um arquivo de outra entrada que sumiu só gera aviso.

Limitações desse sync:

- **UKI não é suportada.** Se `/boot` tem uma UKI (`EFI/Linux/*.efi`), restores que trocam o `/` são recusados antes de qualquer alteração.
- **O initramfs é regenerado com as ferramentas do sistema atual.** Só o `mkinitcpio.conf` e os módulos do kernel vêm do root restaurado; hooks, binários e opções de preset são os do sistema em execução.
- **Subvolumes aninhados acompanham o sistema ativo.** O que vive em subvolume próprio dentro de `@`/`@home` (ex: `/var/lib/machines`, camadas do Docker) fica fora dos snapshots e não é revertido pelo `restore`. Entre o restore e o reboot esses caminhos ficam vazios no sistema em execução; se algo for recriado ali, é preservado como `<nome>.snapg-displaced`.

## Status

Beta. Sem testes de integração ainda — valide o ciclo `save` → `restore` → restaurar o Regret num ambiente descartável antes de confiar como botão de pânico.

## Licença

MIT.
