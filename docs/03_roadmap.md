# MoltBridge – Entwicklungsplan ab Stage 1

Stand 25. Dezember 2026 · Ausgangspunkt `7aa9854` · Entwurf zur Umsetzung

**Nächstes Ziel ist ein verlässlich betreibbarer Telegram-Bot für eine DAO.** Ein Betreiber soll vor der ersten Einladung erkennen, ob die Umgebung geeignet ist, bei Ausfällen rechtzeitig reagieren und einen gesicherten Stand ohne unbeabsichtigten Versand prüfen können. Die anschließende Erweiterung auf mehrere Bots und Bridges setzt neue Verträge mit MoltRepublic voraus.

## 1. Ausgangslage und Reihenfolge

[Stage 1](02_stage_1_telegram.md) beschreibt den gebauten Telegram-Ablauf. Der [Architekturplan](01_moltbridge.md) beschreibt das langfristige Ziel. Diese Roadmap ordnet die nächsten Änderungen und schlägt überprüfbare Freigabekriterien vor. Neue Befehle, Grenzwerte und Protokollfunktionen in diesem Dokument sind Vorschläge.

| Etappe | Ergebnis | Voraussetzung für die Freigabe |
|---|---|---|
| 1.1 | Telegram im betreuten Einzelbetrieb | Textprüfung nachgewiesen, Ausfälle sichtbar, Wiederherstellung erprobt |
| 2 | Kundenbeziehungen und Bots im Consulate | Versionierter Vertrag und getestete Migration bestehender Installationen |
| 3 | Kontrollierte Übernahme durch eine zweite Bridge | Exklusive Betriebsberechtigung, Zustandsabgleich und Vault-Freigabe nachgewiesen |
| 4 | Weitere Messenger | Gemeinsame Schnittstelle an Telegram und Matrix erprobt |
| 5 | Plattformen und Distribution | Installations-, Upgrade- und Lasttests je freigegebener Plattform |

Heute verbindet eine Instanz genau einen Bot über einen API-Schlüssel mit einer lokalen Consulate-Schnittstelle. Sie unterstützt private Textchats, Einmal-Einladungen, Kundenverwaltung, verschlüsselte Speicherung, Tor, Zustellberichte und manuelle Entscheidungen bei unklarem Versand. Der Dienst und seine CLI sind bereits vorhanden. Die [Betriebsgrenzen](limits.md) gelten bis zur jeweiligen Änderung weiter.

### Regeln für alle Etappen

- Nur von der DAO genehmigte Antworten dürfen an Kunden gehen. Auch bei Störungen erzeugt die Bridge keine eigene Kundenantwort.
- Nach einem ungewissen Telegram-Versand bleibt der betroffene Teil bis zur Klärung gesperrt. Eine Übernahme darf diese Sperre nicht aufheben.
- Bei vorgeschriebenem Tor führt ein Proxy-Ausfall zum Warten. Auch Diagnosen und neue Konnektoren müssen diesen Transportweg einhalten.
- Status, Testberichte und Standardprotokolle enthalten keine Nachrichtentexte, Namen, Einladungslinks, Token oder Schlüssel. Kundendetails bleiben bewusst aufgerufenen Verwaltungsbefehlen vorbehalten.
- Jede Änderung am persistenten Zustand braucht einen Test mit einem alten Datenbestand, einem unterbrochenen Upgrade und einem dokumentierten Rückweg.

## 2. Stage 1.1 – Telegram im Einzelbetrieb

### 1.1-A · Testumgebung reproduzierbar machen

**Ort:** [Entwicklungsanleitung](development.md), [Testaufbau](../crates/molt-bridge/tests/real_door/lab.rs), [Integrationstests](../crates/molt-bridge/tests/real_door.rs).

- [ ] Die Voraussetzungen für die sieben Langzeittests einzeln dokumentieren. Alle benötigen `MOLTD` und `DEV_RELAY`. Vier benötigen zusätzlich `MOLT_CHECK` mit dem Pfad zu `molt-check.py`.
- [ ] Vor dem Start benötigte Programme prüfen. Beim Warten auf die Adresse des Relays eine Frist setzen, auch wenn der Prozess keine einzige Zeile schreibt. Bei Abbruch Kindprozesse beenden und einsammeln.
- [ ] Pro Änderung die reguläre Testsuite mit festgeschriebenen Abhängigkeiten ausführen. Tests mit lokalen Sockets brauchen eine Umgebung, die Loopback und Unix-Sockets erlaubt.
- [ ] Die Langzeittests getrennt vor Releases und nach Änderungen am Consulate-Vertrag ausführen. Revisionen beider Projekte, Testauswahl, Laufzeiten und Ergebnis festhalten. Aufgezeichnete Antworten nur nach Prüfung der Unterschiede aktualisieren.

Beispiel für einen vollständigen Lauf bei benachbarten Checkouts und bereits gebauten Programmen im Debug-Profil:

```bash
cargo test --locked
export MOLTD="$PWD/../moltrepublic/target/debug/moltd"
export DEV_RELAY="$PWD/../moltrepublic/target/debug/examples/dev_relay"
export MOLT_CHECK="$PWD/../moltrepublic/scripts/molt-check.py"
cargo test --locked -p molt-bridge --test real_door -- --ignored --nocapture --test-threads 1
```

**Abnahme:** Ein stummes Relay beendet den Test innerhalb der definierten Frist mit einer eindeutigen Meldung. Fehlende Programme werden benannt. Der vollständige Lauf gegen die unterstützte MoltRepublic-Version ist protokolliert. Die reguläre Suite allein belegt diese Kompatibilität nicht.

### 1.1-B · Eignung der DAO vor der ersten Einladung prüfen

[setup.rs](../crates/molt-bridge/src/control/setup.rs) prüft Bot und API-Schlüssel. Die [Schlüsselprüfung](../crates/molt-bridge/src/control/check.rs) fragt die Queue ab. Daraus lässt sich weder die Freigabe von Kundentexten noch der Zustand anderer Knoten ableiten.

- [ ] Mit MoltRepublic klären, welche Angaben der lokale Knoten zuverlässig liefern kann. Getrennt erfassen, ob die Version die Prüfung unterstützt, ob ungeprüfte Texte zurückgehalten werden und ob der Prüfdienst gerade arbeitet.
- [ ] Den Geltungsbereich jeder Auskunft ausweisen. Ein lokaler Erfolg darf keine Aussage über alle Agenten der DAO vortäuschen. Bis eine DAO-weite Auskunft existiert, die Prüfung je lesendem Knoten in der [Einrichtung](setup_telegram.md) dokumentieren.
- [ ] Einen vorgeschlagenen Befehl `molt-bridge doctor` für Konfiguration, Dateirechte, Pfade, Transport, Bot-Identität, Consulate und Textprüfung entwerfen. Lokale Prüfungen ohne Netzwerk erlauben. Keine Testnachricht an Kunden senden.
- [ ] Verhalten bei bestehenden Installationen vor dem Upgrade ankündigen. Eine fehlende Fähigkeit, eine vorübergehend unerreichbare DAO und ein ausgefallenes Prüfmodell getrennt anzeigen.

| Beobachtung | Vorgeschlagenes Verhalten im Kundenbetrieb |
|---|---|
| Alte Version stellt ungeprüfte Texte bereit | Neue Einladungen und Übermittlung neuer Kundentexte sperren, Upgrade erklären |
| Schutzstatus unbekannt | Keine automatische Freigabe, fehlenden Nachweis und betroffene Knoten anzeigen |
| Texte bleiben zurückgehalten, Prüfmodell ausgefallen | Rückstau melden, keine automatische Freigabe der Texte, vereinbarte Speichergrenzen beachten |
| Geprüfter Betrieb wiederhergestellt | Bereits angenommene Nachrichten nach den bestehenden Reihenfolge- und Wiederholungsregeln abarbeiten |

**Abnahme:** Mit synthetischen Kundenprofilen und Texten prüfen, was ein Agent vor und nach Freigabe, nach einer Änderung des Textes und während eines Modellausfalls lesen kann. Auch Namen und JSON-Felder einbeziehen. Die DAO muss die Zugriffsbeschränkung auf ihren Lesepfaden selbst durchsetzen.

### 1.1-C · Speicherbedarf begrenzen und Rückstau sichtbar machen

Die [Aufnahme](../crates/molt-bridge/src/flow/intake.rs) begrenzt wartende Nachrichten je Kunde auf 100 Einträge oder 1 MiB. Diese Zähler bilden die tatsächliche Dateigröße der Datenbank nur teilweise ab.

- [ ] Im [Store](../crates/molt-bridge/src/store/db.rs) logische Nutzdaten, Datenbankgröße und freien Platz des Dateisystems getrennt messen. Platz für Transaktionen, Zustellberichte und Abschluss offener Vorgänge berücksichtigen.
- [ ] Die Planwerte von 10 GB je Instanz, Warnung bei 80 % und 10 % freiem Speicher als Reserve unter Last prüfen. Für kleine Datenträger konfigurierbare Werte vorsehen.
- [ ] Vor der Annahme eines Telegram-Batches die Reserve prüfen. Bei globalem Platzmangel das Polling kontrolliert pausieren. Den Offset erst nach dauerhafter Verarbeitung fortschreiben. Die bestehende Verwerfungsregel für überfüllte einzelne Kundenwarteschlangen separat zählen.
- [ ] In `status --json` Alter der ältesten wartenden Nachricht, belegten Speicher, freie Reserve, Pausengrund und neu verworfene Nachrichten ergänzen. Bestehende Felder beibehalten.
- [ ] Warnungen bei Zustandswechsel und Erholung protokollieren. In der Betriebsanleitung erklären, wie vor Ablauf der Telegram-Aufbewahrung von 24 Stunden reagiert werden kann.

**Abnahme:** Mit kleinem Testbudget, zwei aktiven Kunden und simuliertem Schreibfehler testen. Ein überlasteter Kunde blockiert den anderen bei ausreichender globaler Reserve nicht. Nach einem Neustart fehlen keine bereits bestätigten Daten. Eine globale Pause endet nach ausreichender Entlastung ohne manuelle Änderung des Offsets.

### 1.1-D · Backup und Wiederherstellung trennen

Heute wird der Dienst für die Sicherung gestoppt. Der [Marker](../crates/molt-bridge/src/control/marker.rs) erkennt viele ältere Zustände, aber keine gemeinsame Rücksicherung von Daten und passendem Marker. Der bestehende Ablauf steht in der [Betriebsanleitung](operation.md).

- [ ] `backup` zunächst für den gestoppten Dienst anbieten. Exklusive Sperre nutzen, Sicherung in ein neues Ziel schreiben und erst nach vollständiger Prüfung als fertig kennzeichnen. Schlüssel und Marker aus dem Archiv ausschließen.
- [ ] `restore --verify` auf einer isolierten Kopie ausführen. Format, Lesbarkeit mit separat bereitgestelltem Schlüssel, zusammengehörige Datensätze und offene Zustellungen prüfen. Weder produktive Dateien noch den Marker verändern.
- [ ] Vor Aktivierung die Anzahl offener, ungewisser und möglicherweise wiederholter Vorgänge anzeigen. Das bisherige ausdrückliche Akzeptieren eines alten Zustands bleibt eine eigene Entscheidung.
- [ ] Wiederanlauf nach Verlust des Servers samt separater Schlüsselablage dokumentieren. Bei fehlendem Schlüssel die Grenzen der Wiederherstellung klar benennen.

**Abnahme:** Richtiger und falscher Schlüssel, abgebrochenes Archiv, alter Stand, fehlender Marker und gleichzeitig laufende Instanz sind abgedeckt. Die reine Verifikation öffnet keine Netzwerkverbindung. Eine Wiederherstellungsübung dokumentiert mögliche Doppelzustellungen.

### 1.1-E · Einladungen verwalten

- [ ] Beim Erstellen eine öffentliche Verwaltungs-ID getrennt vom geheimen Einlösecode vergeben. Das bestehende Ausgabeformat für Skripte kompatibel halten.
- [ ] Über `invites` aktive Einladungen samt Ablaufzeit anzeigen. Über `revoke-invite ID` einzelne offene Einladungen widerrufen. Den Link nur bei Erstellung ausgeben.
- [ ] Widerruf und Einlösung im Store atomar gegeneinander entscheiden. Ein Widerruf nach erfolgreicher Einlösung darf keine bereits bestehende Kundenbeziehung löschen.
- [ ] Alte Einladungen bis zum Ablauf weiter unterstützen oder vor der Migration ausdrücklich als ungültig kennzeichnen.

**Abnahme:** Zwei gleichzeitige Einlösungen ergeben höchstens eine Aufnahme. Gewinnt der Widerruf, bleibt der Link auch nach Neustart ungültig. Weder Listen noch Logs enthalten den Code.

### 1.1-F · Freigabe des Telegram-Betriebs

- [ ] Installation auf einem frischen Linux-System mit [Beispielkonfiguration](../scripts/molt-bridge.example.toml) und [systemd-Dienst](../scripts/molt-bridge.service) durchspielen.
- [ ] Mit einem eigenen Testbot und einer Test-DAO Einladung, Nachricht, Abstimmung, Antwort, Bearbeitung, Sperre und Schlüsselwechsel durchspielen. Keine echten Kundendaten verwenden.
- [ ] Tor, DAO und Prüfmodell getrennt abschalten. Sichtbare Warnung, Rückstau und Erholung jeweils dokumentieren.
- [ ] Abhängigkeiten mit [check-advisories.sh](../scripts/check-advisories.sh) prüfen, Ausnahmen in [deny.toml](../deny.toml) nachbewerten und das Ergebnis beim Release festhalten.
- [ ] Versionshinweise, Prüfsummen, Upgrade-Anleitung und getesteten Rückweg gemeinsam mit dem Linux-Binary bereitstellen.

**Freigabe:** Alle Punkte aus 1.1 sind nachgewiesen oder als verbleibende Einschränkung mit Auswirkung und Betriebsentscheidung dokumentiert. Ungeklärte Freigabe von Kundentexten und Verlust bereits angenommener Daten verhindern die Freigabe für echte Kunden.

## 3. Stage 2 – Native Integration in MoltRepublic

### 2-A · Gemeinsamen Vertrag festlegen

Der API-Schlüssel bleibt für klassische Clients verfügbar. Die heute gemeinsam genutzten Limits eines Schlüssels sollen bei gekoppelten Bridges durch getrennte Kundenwarteschlangen ersetzt werden.

| Verantwortung | MoltRepublic | MoltBridge |
|---|---|---|
| Kopplung | Einmalcode, DAO-Identität, Zulassung und Entzug | Maschinenidentität erzeugen, Gegenstelle prüfen, Kopplung speichern |
| Bot-Register | Konten, erlaubte Bridges, Fähigkeiten und Richtlinien | Stabile Anbieter-ID und unterstützte Funktionen melden |
| Kunden | Einladung, Freigabe, Sperre, Generation, Limits | Technische Zuordnung anwenden und lokal filtern |
| Eingang | Ereignisse deduplizieren, Änderungen zuordnen | Ereignis-ID bei Wiederholung und Wechsel des Endpunkts erhalten |
| Ausgang | Beschlossene Aktionen und abschließenden Zustand führen | Aktion ausführen und Ergebnis mit Anbieterreferenz melden |
| Bedienung | Gleiche Rechte und Befehle in UI und MCP | Lokale Diagnose und maschinenlesbaren Status anbieten |

- [ ] Gemeinsam Beispieldaten für unterstützte Versionen, fehlende Rechte, abgelaufene Kopplung, doppelte Ereignisse und unbekannte Aktionen erstellen. Beide Projekte testen gegen dieselben Beispiele.
- [ ] Festlegen, wie ein gemischter Verbund aus älteren und neuen Knoten Funktionen aktiviert. Herkömmliche API-Schlüssel erhalten keine zusätzlichen Rechte.
- [ ] Adressierung über Anbieter, stabile Bot-ID und Kontext definieren. Derselbe Nutzer bei zwei Bots besitzt zwei getrennte Beziehungen. Beschreibungen und Wiki-Inhalte verbleiben in der DAO.
- [ ] Entscheiden, welche lokalen Einstellungen der heutigen TOML-Datei nach der Kopplung bestehen bleiben und wie ein Upgrade sie übernimmt.

**Abnahme:** Ein API-Schlüssel und eine gekoppelte Bridge arbeiten gleichzeitig. Ein Versionskonflikt ist vor dem ersten Versand sichtbar. Ein Ereignis, das an zwei Endpunkten in verschiedenen Batches eintrifft, erzeugt genau eine Anfrage. Eine spätere Bearbeitung bleibt separat erkennbar.

### 2-B · Ersten gekoppelten Bot durchgängig betreiben

- [ ] Mit einem neuen Testbot Kopplung, Einladung durch die DAO, Aufnahme, Nachricht, Entscheidung, Versand und Zustellbeleg umsetzen.
- [ ] Pro Beziehung Limits und faire Verarbeitung prüfen. Zwei gleichzeitig eingelöste Kopien derselben Einladung dürfen nur eine Beziehung aktivieren.
- [ ] Die heutige lokale Sperre hält Arbeit zurück. Die geplante DAO-Sperre verwirft offene Arbeit und entwertet die Generation. Beide Wirkungen in der Bedienung klar unterscheiden. Vor der Verarbeitung nach einem Offline-Zeitraum die aktuelle Richtlinie laden.
- [ ] Zustellbelege für mehrteilige Antworten abbilden. Bei unklarer Annahme durch Telegram manuelle Klärung beibehalten. Nicht unterstützte Aktionen vor der Abstimmung kenntlich machen.
- [ ] Einen zweiten Bot derselben DAO ergänzen. Kunden, Limits, Schlüssel und Antworten getrennt halten.

**Abnahme:** Nach Sperre, erneuter Freigabe und Einspielen eines alten Backups wird keine Nachricht der alten Generation zugestellt. Dieselbe Aktion hat über UI und MCP dieselben Berechtigungen und Auswirkungen. Ein Wechsel des Endpunkts verändert das Ziel einer Antwort nicht.

### 2-C · Bestehende Bots migrieren

1. **Bestand erfassen.** Bot-ID, Kunden, Sperren, offene Einladungen, laufende Anfragen und ungeklärte Zustellungen zählen. Sicherung erstellen und offline prüfen.
2. **Umstellung vorbereiten.** Zielbeziehungen ohne aktiven Versand anlegen. Konflikte einzeln anzeigen. Für bestehende Einladungen vorab festlegen, ob sie ablaufen oder ersetzt werden.
3. **Alten Betrieb leeren.** Neue Aufnahme pausieren, laufende Vorgänge abschließen oder ausdrücklich zuordnen. Bei unklarer Zustellung die Umstellung anhalten. Die Telegram-Aufbewahrungsfrist beachten.
4. **Umschalten.** Alten Poller anhalten, letzten bestätigten Offset übernehmen, Bot-ID und Zuordnungen vergleichen. Erst danach die gekoppelte Instanz aktivieren.
5. **Nachprüfen.** Mit einem Testkunden Empfang und Antwort prüfen. Zähler und offene Vorgänge vergleichen. Alte Berechtigungen erst nach Abschluss gemäß Migrationsvertrag entziehen.

**Rückweg:** Vor der ersten externen Aktion kann der neue Betrieb gestoppt und der unveränderte alte Stand nach Prüfung reaktiviert werden. Nach neuen Eingängen oder Versand zuerst Offsets, Ereignisse und Zustellbelege abgleichen. Bei ungeklärtem Zustand beide Sender angehalten lassen. Den Rückweg vor Freigabe mit einem Abbruch nach jedem Schritt testen.

## 4. Stage 3 – Ausfallsicherheit und Vault

Automatische Übernahme wird erst aktiviert, wenn das Team für einen konkreten Bot nachweisen kann, wann die alte Bridge ihre Berechtigung verliert und welche Aktionen die neue Bridge fortsetzen darf.

### 3-A · Exklusive Betriebsberechtigung

- [ ] In MoltRepublic festlegen, welches Quorum eine zeitlich begrenzte Berechtigung erteilt, wie es Änderungen der Mitgliedschaft behandelt und wie Entscheidungen über Neustarts erhalten bleiben.
- [ ] Gültigkeitszeit, Zeitabweichungen, Erneuerung und fortlaufende Versionsnummer der Berechtigung spezifizieren. Jede Bridge prüft ihre Berechtigung unmittelbar vor Polling und Versand.
- [ ] Bei Ablauf aktive Operationen stoppen. Nach Wiederverbindung zuerst Richtlinien, Berechtigung und Zustellzustand abgleichen. Bei Telegram darf eine passive Reserveinstanz keine Updates konsumieren.

### 3-B · Eingang replizieren

- [ ] Zuerst über einen gemeinsamen Consulate-Endpunkt replizieren. Für getrennte Endpunkte anschließend das verschlüsselte Relay mit Ablaufzeit und Speichergrenzen ergänzen.
- [ ] Nur dauerhaft bestätigte Kopien zählen. Die Empfangsbestätigung des Relays allein reicht dafür nicht aus. Bis zur Bestätigung bleibt die sendende Bridge für die Wiederholung zuständig.
- [ ] Das Ziel von drei Kopien einschließlich Original und das geplante Minimum von einer Kopie getrennt anzeigen. Beim Minimum von eins bleibt ein Verlust bei frühem Ausfall des einzigen Hosts möglich.
- [ ] Mit jedem Anbieter klären, wann ein Ereignis bestätigt werden darf. Die DAO bleibt maßgeblich für ausgehende Aktionen. Bei einer Übernahme zuerst offene Teilzustellungen abgleichen.

### 3-C · Betriebsgeheimnisse über Vault bereitstellen

- [ ] In MoltRepublic für jeden Anwendungsfall festlegen, ob Vault einen Wert an eine berechtigte Maschine freigibt oder die erlaubte Operation selbst ausführt. Im Consulate nur Referenzen speichern.
- [ ] Freigabe, Widerruf, Rotation und Ausfall des Quorums testen. Eine Reserveinstanz erhält vor der Übernahme keine nutzbaren Zugangsdaten.
- [ ] Bei einem Anbieter mit weiterhin gültigen kopierten Token den nötigen manuellen Wechsel im Übernahmeablauf ausweisen. Eine abgelaufene interne Berechtigung macht ein Token beim Anbieter nicht automatisch ungültig.

### Gemeinsame Abnahmematrix

| Störung | Erwartete Beobachtung |
|---|---|
| Netztrennung während der Erneuerung | Nach Fristablauf beginnt der bisherige Inhaber keine aktive Operation |
| Absturz unmittelbar nach Telegram-Annahme | Der Nachfolger kennzeichnet den Versand als ungewiss und wiederholt ihn nicht automatisch |
| Relay voll oder Paket abgelaufen | Fehlende Kopie sichtbar, Quelle behält Verantwortung |
| Ausfall einer Bridge mit bestätigter Replik | Nachfolger setzt am bestätigten Stand fort und beachtet Sperren |
| Vault-Quorum fehlt | Keine unberechtigte Freigabe, Ursache im Status erkennbar |
| Veraltete Bridge kehrt zurück | Keine alten Aktionen vor Abgleich, kein paralleles Polling |

## 5. Stage 4 – Weitere Messenger

- [ ] Erst nach dem zweiten konkreten Anbieter die gemeinsame Schnittstelle stabilisieren. Dafür Telegram und Matrix mit denselben Tests für Eingang, Bearbeitung, Wiederholung, Zielbindung und Belege durchlaufen lassen.
- [ ] Je Anbieter eine Tabelle mit Kontoidentität, Ereignis-ID, Abruf oder Webhook, Authentifizierung, Größenlimits, Wiederholbarkeit, Anhängen und unterstützten Aktionen pflegen.
- [ ] Nur Fähigkeiten anbieten, die die DAO erlaubt und alle für den Bot zugelassenen Bridges ausführen können. Bei Versionsunterschieden betroffene Aktionen sichtbar sperren.

| Reihenfolge gemäß Architekturplan | Erster prüfbarer Ablauf |
|---|---|
| Matrix | Nachricht im freigegebenen Raum, Antwort mit Ereignisbezug, Wiederanlauf nach Synchronisationsabbruch |
| Microsoft Teams | Mandant und Gespräch eindeutig zuordnen, Antwort an dieselbe Unterhaltung |
| Discord | Server, Kanal und Thread auseinanderhalten, fehlende Rechte sichtbar melden |
| E-Mail über IMAP/SMTP | Erneuter Abruf ohne doppelte Anfrage, Antwortbezug erhalten, ungewisse SMTP-Annahme behandeln |

Dateien, Buttons, Gruppen und Reaktionen für Telegram werden je Funktion separat freigegeben. Vor dem ersten Dateitransfer Größenlimit, Speicherung, Prüfung, Löschung und Verhalten bei nicht unterstützten Inhalten festlegen.

## 6. Stage 5 – Distribution und Lasttests

- [ ] Linux auf x86_64 und ARM64 einschließlich Raspberry Pi mit systemd testen. Danach Docker und Podman mit persistenten Volumes und getrennter Schlüsselablage prüfen.
- [ ] Für Windows x86_64 und macOS auf Intel und Apple Silicon zunächst Unix-Sockets, Benutzerrechte, Dateisperren und Signalbehandlung auf Portierbarkeit prüfen. Dienstbetrieb unter Windows und über launchd separat abnehmen.
- [ ] Pro Plattform Neuinstallation, Upgrade, unterbrochenes Upgrade, Sicherung und Wiederanlauf prüfen. Zwei Instanzen auf demselben Host dürfen keine Pfade, Marker, Sockets oder Zugangsdaten verwechseln.
- [ ] Lastprofile für Normalbetrieb, einen sehr aktiven Kunden, viele gleichzeitig aktive Kunden und das Abarbeiten eines Rückstaus nach Ausfall erstellen. Tor und direkte Verbindung getrennt messen.
- [ ] Je Lauf Hardware, Grenzwerte, Durchsatz, Wartezeiten, Speicherbedarf, Datenbankwachstum, verworfene Eingänge und ungewisse Zustellungen erfassen. Grenzwerte anhand der Messungen festlegen und bei Folgereleases vergleichen.

**Abnahme:** Für jede freigegebene Plattform liegen ein reproduzierbarer Build, eine getestete Betriebsanleitung und ein Lastbericht vor. Unterstützte Größenordnungen werden nur für tatsächlich geprüfte Konfigurationen veröffentlicht.

## 7. Erste Arbeitspakete in Umsetzungsreihenfolge

| Paket | Umfang eines überprüfbaren Änderungssets | Abhängigkeit |
|---|---|---|
| 01 | Testanleitung vervollständigen, Relay-Start begrenzen, Fehlerfall testen | Sofort möglich |
| 02 | Lokale Diagnose und Statusfelder für Wartezeit und Speicher ergänzen | Sofort möglich |
| 03 | Aussagekraft der Textprüfung je Knoten mit MoltRepublic vereinbaren und Testantworten festlegen | Abstimmung beider Projekte |
| 04 | Speicherreserve, kontrollierte Pause und Wiederanlauf einführen | Messwerte aus 02 |
| 05 | Einladungen auflisten und widerrufen | Unabhängig von 03 und 04 |
| 06 | Offline-Sicherung und isolierte Prüfung implementieren | Bestehendes Marker-Verhalten durch Tests absichern |
| 07 | Kompatibilitätsprüfung und Freigabe für echte Kunden umsetzen | Vertrag aus 03 |
| 08 | Linux-Release mit Test-DAO, Wiederherstellungsübung und dokumentierten Grenzen abnehmen | 01 bis 07 |

Für jedes Paket gehören die Codeänderung, ein nachvollziehbarer Fehlerfall, ein erfolgreicher Test und die passende Änderung der Betriebsdokumentation zusammen. Erst nach der Abnahme wird das zugehörige Kästchen in dieser Roadmap markiert.
