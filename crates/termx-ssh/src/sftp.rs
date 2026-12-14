//! sftp.rs - pozadi bezici SFTP relace pro "Sftp" tab (prohlizec
//! souboru vedle terminaloveho Connection tabu), viz `termx-gui/src/sftp_browser.rs`.
//!
//! Na rozdil od [`crate::session`] (jeden interaktivni shell kanal,
//! streamovany byte-po-bytu do vestaveneho terminalu) je SFTP
//! pozadavek/odpoved - kazda operace (vypsat adresar, stahnout/nahrat
//! soubor...) ma jasny zacatek a konec. Proto misto souvisleho proudu
//! [`crate::SshEvent`] pouziva jednodussi model "prikaz -> presne jedna
//! odpoved": GUI posle [`SftpCommand`] pres `SftpHandle::cmd_tx`, vlakno
//! na pozadi (vlastni tokio runtime, stejny vzor jako `spawn_ssh_session`)
//! ho provede a posle zpet odpovidajici [`SftpEvent`].
//!
//! Vlastni, NEZAVISLE SSH spojeni (samostatny TCP+auth, ne sdileny kanal
//! s uz bezicim terminalem) - stejny pristup, jaky uz `session.rs`
//! pouziva pro `fetch_stats_output` (samostatny kanal na temze spojeni)
//! by tu znamenal zasahovat do jiz overene a citlive hlavni smycky
//! interaktivniho shellu (`run_session`); samostatne spojeni je naproti
//! tomu plne oddelene a nese jen mensi cenu (jedno navic TCP
//! spojeni+prihlaseni na server) - stejny kompromis, jaky bezne delaji i
//! jina GUI (FileZilla/WinSCP/MobaXterm) mezi terminalem a SFTP panelem.
//!
//! Rekurzivni prenos cele slozky (`DownloadDir`/`UploadDir`) nejdriv
//! posbira SEZNAM vsech souboru (`collect_remote_files`/`collect_local_files`,
//! iterativne pres explicitni zasobnik slozek - ne rekurzivni `async fn`,
//! ktera by bez `Box::pin` v Rustu nesla napsat), pak je postupne
//! prenese jeden po druhem a po kazdem posle `SftpEvent::DirProgress`
//! ("done/total", bez bajtoveho progressu jednotlivych velkych souboru).
//! Existujici cilove soubory se VZDY prepisuji (zadna detekce kolizi) -
//! vedome zjednoduseni pro prvni verzi.
//!
//! POZNAMKA K OVERENI: cely tento soubor (vc. `russh-sftp` 2.4 API -
//! `SftpSession::new`, `read_dir`/`DirEntry`/`Metadata`, `read`/`write`/
//! `create_dir`) byl napsan bez moznosti `cargo build` v tomto prostredi,
//! jen podle dokumentace (docs.rs) - jedina chyba, kterou prvni skutecny
//! build odhalil (`FileAttributes::size` je pole `Option<u64>`, ne
//! metoda), uz je opravena. Napojeni `russh::Channel` -> `SftpSession`
//! (`channel.request_subsystem(true, "sftp")` + `channel.into_stream()`)
//! vychazi z oficialnich prikladu knihovny.

use std::path::PathBuf;
use std::sync::Arc;

use russh_sftp::client::SftpSession;
use termx_core::{AuthMethod, Session};

use crate::handler::TofuHandler;

/// Zapise cely obsah souboru na server - VYTVORI ho, pokud neexistuje, a
/// existujici ZKRATI na nulu.
///
/// POZOR (zjisteno az skutecnym nahranim noveho souboru): `SftpSession::write`
/// z `russh-sftp` otevira soubor JEN s `OpenFlags::WRITE` (bez `CREATE` a
/// `TRUNCATE`) - nahrani souboru, ktery na serveru jeste neexistoval, proto
/// selhalo s "No such file", a prepsani existujiciho delsiho souboru kratsim
/// by v nem nechalo zbytek puvodniho obsahu. `SftpSession::create` pouziva
/// `CREATE | TRUNCATE | WRITE`.
async fn write_remote_file(sftp: &SftpSession, path: &str, data: &[u8]) -> Result<(), russh_sftp::client::error::Error> {
    use tokio::io::AsyncWriteExt as _;
    let mut file = sftp.create(path).await?;
    file.write_all(data).await?;
    file.shutdown().await?;
    Ok(())
}

/// Jedna polozka vypsaneho adresare (soubor nebo podslozka) - zjednodusene
/// (jen to, co prohlizec v `termx-gui` skutecne potrebuje) oproti plnym
/// `russh_sftp::protocol::FileAttributes`.
#[derive(Debug, Clone)]
pub struct SftpEntry {
    pub name: String,
    pub is_dir: bool,
    /// U slozek vzdy `0` (SFTP protokol velikost slozky smysluplne
    /// neudava).
    pub size: u64,
}

/// Prikaz od GUI (`termx-gui::sftp_browser::SftpBrowser`) smerem k
/// bezici SFTP relaci.
pub enum SftpCommand {
    /// Vypsat obsah slozky na dane ABSOLUTNI ceste (pouziva se i pro
    /// pocatecni/domovskou slozku a pro navigaci ".." - `SftpBrowser` si
    /// cestu sam sklada, tady uz prichazi hotova).
    List(String),
    /// Stahnout vzdaleny soubor `remote` (absolutni cesta) do lokalniho
    /// souboru `local` (cesta vybrana pres nativni "Ulozit jako..."
    /// dialog v GUI).
    Download { remote: String, local: PathBuf },
    /// Nahrat lokalni soubor `local` na vzdalenou cestu `remote`
    /// (aktualni slozka + jmeno lokalniho souboru, sestaveno v GUI).
    Upload { local: PathBuf, remote: String },
    /// Nahrat vic vybranych souboru najednou - (lokalni soubor, vzdalena
    /// cesta). Prubeh jako u slozky (`DirProgress`), na konci souhrn
    /// `FilesUploaded`. `remote_dir` je cilova slozka (jen pro hlaseni).
    UploadFiles { files: Vec<(PathBuf, String)>, remote_dir: String },
    /// Stahnout CELOU vzdalenou slozku `remote` (rekurzivne, vc.
    /// podslozek) do lokalni slozky `local` (uz vc. jmena stahovane
    /// slozky - `SftpBrowser` sklada `local` jako
    /// `vybrany_rodic/jmeno_slozky`).
    DownloadDir { remote: String, local: PathBuf },
    /// Nahrat CELOU lokalni slozku `local` (rekurzivne) do vzdalene
    /// slozky `remote` (uz vc. jmena nahravane slozky, obdoba
    /// `DownloadDir`). Chybejici vzdalene podslozky se prubezne
    /// vytvareji (`create_dir`) - SFTP protokol nema "mkdir -p", takze
    /// se vytvari postupne po jednotlivych urovnich.
    UploadDir { local: PathBuf, remote: String },
    /// Prejmenovat/presunout `from` (absolutni cesta) na `to` (absolutni
    /// cesta) - pouzito jen pro prejmenovani v RAMCI stejne slozky
    /// (`SftpBrowser` sklada `to` jako puvodni_slozka/novy_nazev), ale
    /// SFTP `rename` samo o sobe umi i presun mezi slozkami.
    Rename { from: String, to: String },
    /// Smazat soubor (`is_dir == false`) nebo slozku VCETNE OBSAHU
    /// (`is_dir == true`) na dane absolutni ceste. SFTP protokol (stejne
    /// jako POSIX `rmdir`) umi smazat jen prazdnou slozku - puvodne tu
    /// proto mazani neprazdne slozky koncilo holym "Failure: Failure"
    /// serveru. Ted se nejdriv projde cely podstrom
    /// (`collect_remote_tree`), smazou se soubory a pak slozky od
    /// nejhlubsi. GUI pred tim zobrazi potvrzeni s upozornenim na obsah.
    Delete { path: String, is_dir: bool },
    /// Vytvorit novou PRAZDNOU slozku na dane absolutni ceste.
    Mkdir { path: String },
    /// Dodatecne doplnene prihlasovaci udaje po [`SftpEvent::AwaitingCredentials`] -
    /// stejny vzor jako `SshInput::Credentials` v `session.rs`.
    Credentials { username: String, password: String },
}

/// Udalost ze SFTP relace smerem ke GUI.
pub enum SftpEvent {
    /// Transport navazan, ale `Session::auth` nema vyplneneho uzivatele -
    /// `SftpBrowser` v tomto stavu zobrazi jednoduchy formular
    /// (uzivatel/heslo), stejne jako `ConnState::AwaitingCredentials` u
    /// terminalu (jen ne primo v terminalovem bufferu, ale jako bezne
    /// textove pole - SFTP prohlizec zadny "terminal" nema).
    AwaitingCredentials,
    /// Predchozi pokus o prihlaseni byl odmitnut - relace pokracuje,
    /// GUI muze nabidnout dalsi pokus (stejne jako `SshEvent::AuthFailed`).
    AuthFailed(String),
    /// Uspesne pripojeno a autentizovano - `home` je pocatecni
    /// (domovska) slozka vzdaleneho uctu, ktere se `SftpBrowser` prvne
    /// zeptal pres `canonicalize(".")`.
    Connected { home: String },
    /// Chyba jednotlive operace (vypsani/stazeni/nahrani/...) - NEUKONCUJE
    /// relaci, jen se zobrazi jako chybova hlaska (`SftpBrowser::status`).
    Error(String),
    /// Odpoved na [`SftpCommand::List`].
    Listing { path: String, entries: Vec<SftpEntry> },
    Downloaded { remote: String, local: PathBuf },
    Uploaded { local: PathBuf, remote: String },
    /// Prubezny postup hromadneho prenosu (`DownloadDir`/`UploadDir`/
    /// `UploadFiles`) - posila se po KAZDEM jednotlivem souboru (i po
    /// tom, ktery selhal), aby `SftpBrowser` mohl zobrazit "done/total".
    /// Zamerne bez bajtove/procentualni presnosti u velkych souboru.
    DirProgress { done: usize, total: usize },
    /// Hromadny prenos dokoncen - SOUHRN: `ok` z `total` souboru proslo,
    /// `failed` = (cesta, chyba) tech, ktere selhaly. Jednotlive chyby se
    /// behem prenosu zamerne NEposilaji jako `Error` (u stovek souboru
    /// by se navzajem prepisovaly a nakonec je prepsala i zprava
    /// o dokonceni) - GUI je ukaze najednou v souhrnu.
    DirDownloaded { remote: String, local: PathBuf, ok: usize, total: usize, failed: Vec<(String, String)> },
    DirUploaded { local: PathBuf, remote: String, ok: usize, total: usize, failed: Vec<(String, String)> },
    /// Souhrn [`SftpCommand::UploadFiles`] - `remote_dir` je cilova slozka.
    FilesUploaded { remote_dir: String, ok: usize, total: usize, failed: Vec<(String, String)> },
    /// Odpoved na [`SftpCommand::Rename`].
    Renamed { from: String, to: String },
    /// Odpoved na [`SftpCommand::Delete`].
    Deleted { path: String },
    /// Odpoved na [`SftpCommand::Mkdir`].
    Created { path: String },
    /// Spojeni skoncilo (chybou i cistě) - `SftpBrowser` uz na tomto
    /// handle dal nic neposila.
    Closed,
}

/// Uchyt na bezici SFTP relaci - vstupni odesilac a vystupni prijemce,
/// stejny vzor jako `SshHandle`.
pub struct SftpHandle {
    pub cmd_tx: tokio::sync::mpsc::UnboundedSender<SftpCommand>,
    pub event_rx: std::sync::mpsc::Receiver<SftpEvent>,
}

/// Zalozi novou SFTP relaci na samostatnem vlakne (vlastni jednovlaknovy
/// tokio runtime, stejne jako `spawn_ssh_session`) a vrati uchyt pro
/// komunikaci s ni. Nikdy nepanikari - kazda chyba se preda jako
/// [`SftpEvent::Error`]/`Closed`.
pub fn spawn_sftp_session(session: Session) -> SftpHandle {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<SftpCommand>();
    let (event_tx, event_rx) = std::sync::mpsc::channel::<SftpEvent>();

    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                let _ = event_tx.send(SftpEvent::Error(format!("nepodařilo se spustit síťové vlákno: {e}")));
                let _ = event_tx.send(SftpEvent::Closed);
                return;
            }
        };

        runtime.block_on(async move {
            let mut cmd_rx = cmd_rx;
            if let Err(e) = run_sftp_session(&session, &mut cmd_rx, &event_tx).await {
                let _ = event_tx.send(SftpEvent::Error(e.to_string()));
            }
            let _ = event_tx.send(SftpEvent::Closed);
        });
    });

    SftpHandle { cmd_tx, event_rx }
}

/// Spoji absolutni cestu slozky `dir` se jmenem `name` - SFTP protokol
/// vzdy pouziva '/' jako oddelovac, bez ohledu na OS ciloveho serveru.
fn join_remote(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Rekurzivne posbira vsechny SOUBORY (ne slozky) pod `remote_root` -
/// pro kazdy vrati (absolutni vzdalena cesta, cesta relativni k
/// `remote_root`, pouzita pro sestaveni odpovidajici lokalni cesty pri
/// stahovani). Iterativni (explicitni zasobnik slozek k projiti), ne
/// rekurzivni `async fn` - ta by bez `Box::pin` v Rustu nesla napsat.
async fn collect_remote_files(sftp: &SftpSession, remote_root: &str) -> anyhow::Result<Vec<(String, String)>> {
    let mut files = Vec::new();
    let mut dirs = vec![remote_root.to_string()];

    while let Some(dir) = dirs.pop() {
        let read_dir = sftp
            .read_dir(dir.as_str())
            .await
            .map_err(|e| anyhow::anyhow!("nelze vypsat „{dir}“: {e}"))?;

        for entry in read_dir {
            let meta = entry.metadata();
            let full = join_remote(&dir, &entry.file_name());
            if meta.is_dir() {
                dirs.push(full);
            } else {
                let rel = full.strip_prefix(remote_root).unwrap_or(&full).trim_start_matches('/').to_string();
                files.push((full, rel));
            }
        }
    }

    Ok(files)
}

/// Lokalni obdoba `collect_remote_files` - rekurzivne posbira vsechny
/// SOUBORY pod `local_root` (bezne synchronni `std::fs::read_dir`,
/// zamerne bez `spawn_blocking` - jde o lokalni disk, ne sit, takze i u
/// vetsich stromu je to v ramci tohoto jednovlaknoveho runtime
/// prijatelne kratke zablokovani).
///
/// Vraci `(soubory, slozky)`: soubory jako (lokalni cesta, relativni
/// cesta s "/"), slozky jako relativni cesty serazene podle hloubky
/// (rodic vzdy pred potomkem) - aby `UploadDir` vytvoril i prazdne
/// podslozky a ve spravnem poradi.
fn collect_local_files(local_root: &std::path::Path) -> anyhow::Result<(Vec<(PathBuf, String)>, Vec<String>)> {
    let rel_of = |path: &std::path::Path| {
        path.strip_prefix(local_root)
            .unwrap_or(path)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/")
    };
    let mut files = Vec::new();
    let mut rel_dirs = Vec::new();
    let mut dirs = vec![local_root.to_path_buf()];

    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                rel_dirs.push(rel_of(&path));
                dirs.push(path);
            } else if file_type.is_file() {
                files.push((path.clone(), rel_of(&path)));
            }
        }
    }
    rel_dirs.sort_by_key(|d| d.matches('/').count());

    Ok((files, rel_dirs))
}

/// Smaze vzdalenou slozku `root` VCETNE OBSAHU (viz `SftpCommand::Delete`).
/// Projde podstrom (iterativne, stejne jako `collect_remote_files`),
/// smaze vsechny soubory (vc. symlinku - ty se `remove_file` smazou samy,
/// do slozky, na kterou ukazuji, se NEleze: `read_dir` vraci atributy
/// odkazu, ne cile) a pak slozky od nejhlubsi po `root`.
async fn remove_remote_tree(sftp: &SftpSession, root: &str) -> anyhow::Result<()> {
    let mut files = Vec::new();
    let mut all_dirs = vec![root.to_string()];
    let mut stack = vec![root.to_string()];
    while let Some(dir) = stack.pop() {
        let read_dir = sftp
            .read_dir(dir.as_str())
            .await
            .map_err(|e| anyhow::anyhow!("nelze vypsat „{dir}“: {e}"))?;
        for entry in read_dir {
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let full = join_remote(&dir, &name);
            if entry.metadata().is_dir() {
                all_dirs.push(full.clone());
                stack.push(full);
            } else {
                files.push(full);
            }
        }
    }
    for f in &files {
        sftp.remove_file(f.as_str()).await.map_err(|e| anyhow::anyhow!("nelze smazat „{f}“: {e}"))?;
    }
    // Nejhlubsi slozky prvni (vic "/" = hloubeji), `root` posledni.
    all_dirs.sort_by_key(|d| std::cmp::Reverse(d.matches('/').count()));
    for d in &all_dirs {
        sftp.remove_dir(d.as_str()).await.map_err(|e| anyhow::anyhow!("nelze smazat složku „{d}“: {e}"))?;
    }
    Ok(())
}

/// Prihlaseni privatnim klicem - lokalni kopie `session.rs::authenticate_private_key`
/// (SFTP relace je zamerne zcela nezavisle spojeni, viz modulovy komentar
/// nahore, takze si tuto malou funkci nesdili pres modul).
async fn authenticate_private_key(
    handle: &mut russh::client::Handle<TofuHandler>,
    username: &str,
    key_path: &str,
    passphrase: Option<&str>,
) -> anyhow::Result<()> {
    if username.trim().is_empty() {
        anyhow::bail!("pro přihlášení privátním klíčem musí být v nastavení serveru vyplněné uživatelské jméno");
    }
    let keypair = russh_keys::load_secret_key(key_path, passphrase)
        .map_err(|e| anyhow::anyhow!("nelze načíst privátní klíč ({key_path}): {e}"))?;
    let authenticated = handle
        .authenticate_publickey(username, Arc::new(keypair))
        .await
        .map_err(|e| anyhow::anyhow!("SSH autentizace klíčem selhala: {e}"))?;
    if !authenticated {
        anyhow::bail!("SSH server odmítl přihlášení tímto privátním klíčem (zkontrolujte cestu ke klíči, pasfrázi a uživatelské jméno)");
    }
    Ok(())
}

async fn run_sftp_session(
    session: &Session,
    cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SftpCommand>,
    event_tx: &std::sync::mpsc::Sender<SftpEvent>,
) -> anyhow::Result<()> {
    let config = Arc::new(russh::client::Config::default());
    let addr = (session.host.as_str(), session.port);

    let mut handle = russh::client::connect(config, addr, TofuHandler)
        .await
        .map_err(|e| anyhow::anyhow!("SSH připojení selhalo: {e}"))?;

    // Rozliseni podle zpusobu prihlaseni - viz `session.rs::run_session`
    // pro stejny vzor a podrobne zduvodneni. `PrivateKey` (na rozdil od
    // hesla) nema zadny interaktivni "zkus znovu" cyklus.
    match &session.auth {
        AuthMethod::PrivateKey { username, key_path, passphrase } => {
            authenticate_private_key(&mut handle, username, key_path, passphrase.as_deref()).await?;
        }
        AuthMethod::Agent { .. } => {
            anyhow::bail!("přihlášení přes ssh-agent zatím není v SFTP prohlížeči implementováno")
        }
        AuthMethod::Password { .. } | AuthMethod::None => {
            let early_auth = match &session.auth {
                AuthMethod::Password { username, password } if !username.trim().is_empty() => {
                    Some((username.clone(), password.clone()))
                }
                _ => None,
            };

            // Stejna smycka opakovanych pokusu jako `session.rs::run_session` -
            // viz tam pro podrobne zduvodneni (zpetna vazba "když nemáme login
            // úspěšný tak už se k zadání nedostaneme").
            let mut creds = early_auth;
            if creds.is_none() {
                let _ = event_tx.send(SftpEvent::AwaitingCredentials);
            }
            loop {
                let (username, password) = match creds.take() {
                    Some(c) => c,
                    None => loop {
                        match cmd_rx.recv().await {
                            Some(SftpCommand::Credentials { username, password }) => break (username, password),
                            Some(_) => continue,
                            None => return Ok(()),
                        }
                    },
                };

                let authenticated = handle
                    .authenticate_password(&username, &password)
                    .await
                    .map_err(|e| anyhow::anyhow!("SSH autentizace selhala: {e}"))?;

                if authenticated {
                    break;
                }

                let _ = event_tx.send(SftpEvent::AuthFailed(
                    "SSH autentizace odmítnuta - zkontrolujte uživatelské jméno a heslo".to_string(),
                ));
            }
        }
    }

    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| anyhow::anyhow!("nelze otevřít SSH kanál: {e}"))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| anyhow::anyhow!("server nepodporuje SFTP subsystém: {e}"))?;

    let sftp = SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| anyhow::anyhow!("inicializace SFTP relace selhala: {e}"))?;

    let home = sftp.canonicalize(".").await.unwrap_or_else(|_| "/".to_string());
    let _ = event_tx.send(SftpEvent::Connected { home });

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            SftpCommand::List(path) => match sftp.read_dir(path.as_str()).await {
                Ok(read_dir) => {
                    let mut entries: Vec<SftpEntry> = read_dir
                        .map(|entry| {
                            let meta = entry.metadata();
                            SftpEntry {
                                name: entry.file_name(),
                                is_dir: meta.is_dir(),
                                size: meta.size.unwrap_or(0),
                            }
                        })
                        .collect();
                    // Slozky prvni, pak abecedne (bez ohledu na
                    // velikost pismen) - stejne razeni, jake uzivatel
                    // cekaji z bezneho souboroveho manazeru.
                    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
                    let _ = event_tx.send(SftpEvent::Listing { path, entries });
                }
                Err(e) => {
                    let _ = event_tx.send(SftpEvent::Error(format!("nelze vypsat „{path}“: {e}")));
                }
            },
            SftpCommand::Download { remote, local } => match sftp.read(remote.as_str()).await {
                Ok(data) => match std::fs::write(&local, &data) {
                    Ok(()) => {
                        let _ = event_tx.send(SftpEvent::Downloaded { remote, local });
                    }
                    Err(e) => {
                        let _ = event_tx.send(SftpEvent::Error(format!("zápis „{}“ selhal: {e}", local.display())));
                    }
                },
                Err(e) => {
                    let _ = event_tx.send(SftpEvent::Error(format!("stažení „{remote}“ selhalo: {e}")));
                }
            },
            SftpCommand::Upload { local, remote } => match std::fs::read(&local) {
                Ok(data) => match write_remote_file(&sftp, remote.as_str(), &data).await {
                    Ok(()) => {
                        let _ = event_tx.send(SftpEvent::Uploaded { local, remote });
                    }
                    Err(e) => {
                        let _ = event_tx.send(SftpEvent::Error(format!("nahrání „{remote}“ selhalo: {e}")));
                    }
                },
                Err(e) => {
                    let _ = event_tx.send(SftpEvent::Error(format!("čtení „{}“ selhalo: {e}", local.display())));
                }
            },
            SftpCommand::UploadFiles { files, remote_dir } => {
                let total = files.len();
                let mut failed: Vec<(String, String)> = Vec::new();
                for (idx, (local, remote)) in files.iter().enumerate() {
                    let outcome = match std::fs::read(local) {
                        Ok(data) => write_remote_file(&sftp, remote.as_str(), &data).await.map_err(|e| e.to_string()),
                        Err(e) => Err(e.to_string()),
                    };
                    if let Err(e) = outcome {
                        failed.push((local.display().to_string(), e));
                    }
                    let _ = event_tx.send(SftpEvent::DirProgress { done: idx + 1, total });
                }
                let ok = total - failed.len();
                let _ = event_tx.send(SftpEvent::FilesUploaded { remote_dir, ok, total, failed });
            }
            SftpCommand::DownloadDir { remote, local } => match collect_remote_files(&sftp, &remote).await {
                Ok(files) => {
                    let total = files.len();
                    let mut failed: Vec<(String, String)> = Vec::new();
                    for (idx, (remote_path, rel_path)) in files.iter().enumerate() {
                        let mut local_path = local.clone();
                        for part in rel_path.split('/') {
                            local_path.push(part);
                        }
                        let outcome: anyhow::Result<()> = (|| {
                            if let Some(parent) = local_path.parent() {
                                std::fs::create_dir_all(parent)?;
                            }
                            Ok(())
                        })();
                        let outcome = match outcome {
                            Ok(()) => match sftp.read(remote_path.as_str()).await {
                                Ok(data) => std::fs::write(&local_path, &data).map_err(anyhow::Error::from),
                                Err(e) => Err(anyhow::anyhow!("{e}")),
                            },
                            Err(e) => Err(e),
                        };
                        if let Err(e) = outcome {
                            failed.push((remote_path.clone(), e.to_string()));
                        }
                        let _ = event_tx.send(SftpEvent::DirProgress { done: idx + 1, total });
                    }
                    let ok = total - failed.len();
                    let _ = event_tx.send(SftpEvent::DirDownloaded { remote, local, ok, total, failed });
                }
                Err(e) => {
                    let _ = event_tx.send(SftpEvent::Error(format!("nelze projít „{remote}“: {e}")));
                }
            },
            SftpCommand::UploadDir { local, remote } => match collect_local_files(&local) {
                Ok((files, dirs)) => {
                    let total = files.len();
                    // OPRAVA: drive se vytvarely jen PODslozky - samotna
                    // nahravana slozka (`remote`) ne, takze soubory primo
                    // v ni nemely kam zapsat (kazdy skoncil chybou) a
                    // "nahrana" slozka na serveru vubec nebyla. Ted se
                    // nejdriv vytvori ona a pak vsechny podslozky (vc.
                    // prazdnych), vzdy rodic pred potomkem - `dirs` jsou
                    // serazene podle hloubky (SFTP nema "mkdir -p").
                    // Chyba "uz existuje" se zamerne ignoruje (existujici
                    // cil se doplni/prepise); jinou chybu ohlasi az zapis
                    // souboru, ktery do ni miri.
                    let _ = sftp.create_dir(remote.as_str()).await;
                    for rel_dir in &dirs {
                        let remote_dir = join_remote(&remote, rel_dir);
                        let _ = sftp.create_dir(remote_dir.as_str()).await;
                    }
                    let mut failed: Vec<(String, String)> = Vec::new();
                    for (idx, (local_path, rel_path)) in files.iter().enumerate() {
                        let remote_path = join_remote(&remote, rel_path);
                        let outcome = match std::fs::read(local_path) {
                            Ok(data) => write_remote_file(&sftp, remote_path.as_str(), &data).await.map_err(|e| anyhow::anyhow!("{e}")),
                            Err(e) => Err(anyhow::anyhow!("{e}")),
                        };
                        if let Err(e) = outcome {
                            failed.push((local_path.display().to_string(), e.to_string()));
                        }
                        let _ = event_tx.send(SftpEvent::DirProgress { done: idx + 1, total });
                    }
                    // Souhrn vc. seznamu chyb - drive kazdou chybu prepsala
                    // zprava "Nahráno" a vypadalo to, ze vse proslo.
                    let ok = total - failed.len();
                    let _ = event_tx.send(SftpEvent::DirUploaded { local, remote, ok, total, failed });
                }
                Err(e) => {
                    let _ = event_tx.send(SftpEvent::Error(format!("nelze projít „{}“: {e}", local.display())));
                }
            },
            SftpCommand::Rename { from, to } => match sftp.rename(from.as_str(), to.as_str()).await {
                Ok(()) => {
                    let _ = event_tx.send(SftpEvent::Renamed { from, to });
                }
                Err(e) => {
                    let _ = event_tx.send(SftpEvent::Error(format!("přejmenování selhalo: {e}")));
                }
            },
            SftpCommand::Delete { path, is_dir } => {
                let result = if is_dir {
                    remove_remote_tree(&sftp, &path).await
                } else {
                    sftp.remove_file(path.as_str()).await.map_err(|e| anyhow::anyhow!("{e}"))
                };
                match result {
                    Ok(()) => {
                        let _ = event_tx.send(SftpEvent::Deleted { path });
                    }
                    Err(e) => {
                        let _ = event_tx.send(SftpEvent::Error(format!("smazání „{path}“ selhalo: {e}")));
                    }
                }
            }
            SftpCommand::Mkdir { path } => match sftp.create_dir(path.as_str()).await {
                Ok(()) => {
                    let _ = event_tx.send(SftpEvent::Created { path });
                }
                Err(e) => {
                    let _ = event_tx.send(SftpEvent::Error(format!("vytvoření složky „{path}“ selhalo: {e}")));
                }
            },
            // Uz autentizovano - dalsi zprava tohoto typu (nemela by
            // nastat) se proste ignoruje, stejne jako v `session.rs`.
            SftpCommand::Credentials { .. } => {}
        }
    }

    Ok(())
}
