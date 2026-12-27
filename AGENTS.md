# Arbeiten an MoltBridge

Diese Regeln gelten für das gesamte Repository. Sie übertragen die Arbeitsweise
aus der zentralen `CLAUDE.md` von MoltRepublic auf die eigenständige Rust-Bridge.

## Vorgehen

- Pläne und Roadmaps immer auf Englisch schreiben, auch bei Überarbeitungen.
  Mit dem Nutzer auf Deutsch kommunizieren, sofern er nichts anderes wünscht.
- Liefere echtes, überprüfbares Verhalten. Simulationen klar auf Tests beschränken.
- Vor größeren Änderungen Bestand, Spezifikation und Tests lesen, dann den Plan
  festhalten. Sicherheitskritische Abläufe vor der Implementierung entwerfen.
  Bestehendes Verhalten und offene Vorschläge in der Dokumentation unterscheiden.
- Bei echten Produktentscheidungen und folgenreichen Unklarheiten früh nachfragen.
  Freigegebene Arbeit selbstständig zu Ende führen, ohne wiederholt nach dem
  Weiterarbeiten zu fragen. Keine Fristen erfinden. Konkrete Hindernisse benennen.
- Vor eigener Implementierung eines komplexen Mechanismus etablierte Bibliotheken
  und Referenzimplementierungen prüfen. Tatsächliche API und Quellcode lesen,
  Wartung, Lizenz, Abhängigkeiten und Eignung bewerten. Die Entscheidung je
  Komponente im Plan begründen. Spezifikationen prüfen und Annahmen mit Compiler
  und Tests absichern.
- Direkt auf `master` arbeiten. Eigene temporäre Arbeitszweige vor Abschluss
  integrieren und aufräumen. Bei widersprüchlichen Branch-Vorgaben nachfragen.
  Fremde Änderungen bewahren und aus eigenen Commits heraushalten.

## Tests und Abschluss

- Neues Verhalten und Fehlerkorrekturen mit einem Test beginnen. Den erwarteten
  Fehler beobachten und erst dann implementieren. Grenzfälle, Neustart und
  Wiederholung prüfen, soweit sie das Verhalten betreffen.
- Für Rust-Änderungen die betroffenen Tests und die reguläre Suite mit
  `cargo test --locked` ausführen. `cargo clippy --locked --all-targets`
  einschließlich Tests ohne Warnungen halten. In Tests aussagekräftiges
  `.expect("…")` verwenden und `.unwrap()` vermeiden.
- Tests mit externen Diensten separat kennzeichnen. Für den Consulate-Vertrag die
  Anleitung in [docs/archive/development.md](docs/archive/development.md) und die Voraussetzungen
  in [real_door.rs](crates/molt-bridge/tests/real_door.rs) beachten. Ausgelassene
  Tests benennen. Vor Releases `scripts/check-advisories.sh` ausführen.
- Jeden abgeschlossenen Änderungssatz im Diff prüfen, Befunde beheben und erneut
  verifizieren. Dokumentationsstatus und Verweise gleichzeitig aktualisieren.
  Bei reinen Textänderungen Inhalt, Links und Diff prüfen. An sinnvollen, geprüften
  Zwischenständen committen. Nur auf ausdrücklichen Auftrag pushen.

## Vertraulichkeit und Bedienung

- Keine Daten realer DAOs, Mitglieder oder Kunden in das Repository, in
  Commit-Texte oder Diagnosen übernehmen. Auch Namen, Titel, Pfade, Ausschnitte
  und Metadaten schützen. Nur erfundene Testdaten verwenden. Befunde aus dem
  Betrieb auf anonyme Mengen und Strukturen beschränken.
- Keine konkreten Geheimnisse, Hinweise auf deren Existenz oder Ablageorte in
  versionierten Artefakten oder Commit-Texten hinterlassen. Generische
  Ausschlusspfade ohne erklärende Kommentare verwenden.
- CLI-Ausgaben und Fehler kurz und handlungsorientiert schreiben. Ein Eintrag
  pro Zeile, Abhilfe einmal zusammenfassen. Konfigurationsschlüssel nur nennen,
  wenn sie unmittelbar helfen. Protokolle einzeilig mit strukturierten Feldern
  schreiben. In Bedienoberflächen und HTML einfache Bindestriche verwenden.
