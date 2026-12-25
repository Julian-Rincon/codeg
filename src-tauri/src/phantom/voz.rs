//! Phantom trae su propia voz (la voz en vivo del compositor). El dictado que
//! llegó con Codeg 0.60 nace apagado: quien lo quiera lo enciende en
//! Ajustes → Voice Input. Solo se escribe si ese ajuste nunca se guardó, así
//! que encenderlo se respeta en los siguientes arranques.

use sea_orm::DatabaseConnection;

use crate::db::service::app_metadata_service;
use crate::voice::settings::{self, SETTINGS_KEY};
use crate::voice::VoiceSettings;

/// Guarda «dictado apagado» si todavía no hay ajustes de voz. Un fallo no
/// detiene el arranque.
pub async fn dictado_apagado_por_defecto(conn: &DatabaseConnection) {
    match app_metadata_service::get_value(conn, SETTINGS_KEY).await {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(e) => {
            tracing::warn!("[phantom] no se pudieron leer los ajustes de voz: {e}");
            return;
        }
    }
    let ajustes = VoiceSettings {
        enabled: false,
        ..VoiceSettings::default()
    };
    if let Err(e) = settings::save(conn, ajustes).await {
        tracing::warn!("[phantom] no se pudo apagar el dictado por defecto: {e:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_helpers::fresh_in_memory_db;

    #[tokio::test]
    async fn una_base_sin_ajustes_queda_con_el_dictado_apagado() {
        let db = fresh_in_memory_db().await;
        dictado_apagado_por_defecto(&db.conn).await;
        assert!(!settings::load(&db.conn).await.enabled);
    }

    #[tokio::test]
    async fn encenderlo_se_respeta_en_el_siguiente_arranque() {
        let db = fresh_in_memory_db().await;
        dictado_apagado_por_defecto(&db.conn).await;
        settings::save(&db.conn, VoiceSettings::default())
            .await
            .unwrap();
        dictado_apagado_por_defecto(&db.conn).await;
        assert!(settings::load(&db.conn).await.enabled);
    }
}
