/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::Path;

use rusqlite::Connection;

use crate::shared::{DB_INIT_PRAGMAS, DB_PRAGMAS};
use crate::webstorage::OriginEntry;
use crate::webstorage::engines::WebStorageEngine;

pub struct SqliteEngine {
    connection: Connection,
}

impl SqliteEngine {
    pub fn new(db_dir: &Path) -> rusqlite::Result<Self> {
        let connection = Connection::open(db_dir.join("webstorage.sqlite"))?;
        for pragma in DB_INIT_PRAGMAS.iter() {
            let _ = connection.execute(pragma, []);
        }
        for pragma in DB_PRAGMAS.iter() {
            let _ = connection.execute(pragma, []);
        }
        connection.execute("CREATE TABLE IF NOT EXISTS data (id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT, value TEXT);", [])?;
        Ok(SqliteEngine { connection })
    }
}

impl WebStorageEngine for SqliteEngine {
    type Error = rusqlite::Error;

    fn load(&self) -> Result<OriginEntry, Self::Error> {
        let mut stmt = self.connection.prepare("SELECT key, value FROM data;")?;
        let rows = stmt.query_map([], |row| {
            let key: String = row.get(0)?;
            let value: String = row.get(1)?;
            Ok((key, value))
        })?;

        let mut map = OriginEntry::default();
        for row in rows {
            let (key, value) = row?;
            map.insert(key, value);
        }
        Ok(map)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.connection.execute("DELETE FROM data;", [])?;
        Ok(())
    }

    fn delete(&mut self, key: &str) -> Result<(), Self::Error> {
        self.connection
            .execute("DELETE FROM data WHERE key = ?;", [key])?;
        Ok(())
    }

    fn set(&mut self, key: &str, value: &str) -> Result<(), Self::Error> {
        // update or insert
        //
        // TODO: Replace this with an UPSERT once the schema guarantees a
        // UNIQUE/PRIMARY KEY constraint on `key`.
        let tx = self.connection.transaction()?;
        let rows = tx.execute("UPDATE data SET value = ? WHERE key = ?", [value, key])?;
        if rows == 0 {
            tx.execute("INSERT INTO data (key, value) VALUES (?, ?)", [key, value])?;
        }
        tx.commit()?;
        Ok(())
    }
}
