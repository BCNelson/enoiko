use chrono::Utc;
use sqlx::{PgPool, Row, types::Uuid};
use std::sync::Arc;

use crate::common::errors::DomainError;
use crate::domain::entities::calendar::Calendar;
use crate::domain::repositories::calendar_repository::{
    CalendarRepository, CalendarRepositoryResult,
};
use crate::domain::services::path_service::normalize_storage_name;

pub struct CalendarPgRepository {
    pool: Arc<PgPool>,
}

impl CalendarPgRepository {
    pub fn new(pool: Arc<PgPool>) -> Self {
        Self { pool }
    }

    /// The collection's maintained CalendarServer `getctag`.
    ///
    /// Read, not computed: `20261223120000_ctag_maintained_by_trigger.sql`
    /// keeps the column current from the member tables with the SAME md5
    /// expression this function used to run per PROPFIND, so the value is
    /// unchanged and the read is now O(1) in the collection's size.
    ///
    /// Still content-derived, which is the point: the stored tag can be
    /// recomputed and compared, so a consistency check can prove it matches
    /// the data rather than trusting it.
    pub async fn content_ctags(
        &self,
        calendar_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, String>, DomainError> {
        if calendar_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows = sqlx::query(
            r#"
            SELECT c.id, c.ctag AS ctag
            FROM caldav.calendars c
            WHERE c.id = ANY($1)
            "#,
        )
        .bind(calendar_ids)
        .fetch_all(&*self.pool)
        .await
        .map_err(|e| {
            DomainError::database_error(format!("Failed to compute calendar ctags: {}", e))
        })?;

        Ok(rows
            .into_iter()
            .map(|row| (row.get::<Uuid, _>("id"), row.get::<String, _>("ctag")))
            .collect())
    }

    /// `EXISTS` short-circuit for the login provisioning hook, which only
    /// needs to know whether the user owns ANY calendar. The old
    /// `list_calendars_by_owner(..).is_empty()` hydrated every owned
    /// `Calendar` row (8 cols incl. description/color TEXT) on EVERY login
    /// just to test emptiness — the ROUND9 §7 `Drive::is_empty` COUNT→EXISTS
    /// pattern (benches/ROUND13.md §Q2).
    pub async fn has_owned_calendar(&self, owner_id: Uuid) -> CalendarRepositoryResult<bool> {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM caldav.calendars WHERE owner_id = $1)")
                .bind(owner_id)
                .fetch_one(&*self.pool)
                .await
                .map_err(|e| {
                    DomainError::database_error(format!("Failed to probe owned calendars: {}", e))
                })?;
        Ok(exists)
    }
}

impl CalendarRepository for CalendarPgRepository {
    async fn create_calendar(&self, calendar: Calendar) -> CalendarRepositoryResult<Calendar> {
        // NFC-normalize the caller-supplied display name at the last
        // touch before bind — same choke-point pattern the storage.files
        // / storage.folders repos use (see docs/plan/nfc-normalization.md
        // / migrate.rs module doc). macOS CalDAV clients emit NFD in the
        // display-name field just as Finder does in the filename field;
        // NC-desktop / Thunderbird would then miss the calendar on their
        // NFC-normalized lookup path. Same class of bug as
        // AtalayaLabs/OxiCloud#706, different table.
        let normalized_name = normalize_storage_name(calendar.name());
        let row = sqlx::query(
            r#"
            INSERT INTO caldav.calendars (id, name, owner_id, description, color, created_at, updated_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            RETURNING id, name, owner_id, description, color, created_at, updated_at
            "#
        )
        .bind(calendar.id())
        .bind(&normalized_name)
        .bind(calendar.owner_id())
        .bind(calendar.description())
        .bind(calendar.color())
        .bind(calendar.created_at())
        .bind(calendar.updated_at())
        .fetch_one(&*self.pool)
        .await
        .map_err(|e| DomainError::database_error(format!("Failed to create calendar: {}", e)))?;

        // Build the Calendar object using its with_id constructor
        let result = Calendar::with_id(
            row.get("id"),
            row.get("name"),
            row.get("owner_id"),
            row.get("description"),
            row.get("color"),
            row.get("created_at"),
            row.get("updated_at"),
        )
        .map_err(|e| {
            DomainError::database_error(format!("Failed to create calendar object: {}", e))
        })?;

        Ok(result)
    }

    async fn update_calendar(&self, calendar: Calendar) -> CalendarRepositoryResult<Calendar> {
        // NFC-normalize on rename — see `create_calendar` for the why.
        let normalized_name = normalize_storage_name(calendar.name());
        let now = Utc::now();
        let row = sqlx::query(
            r#"
            UPDATE caldav.calendars
            SET name = $1, description = $2, color = $3, updated_at = $4
            WHERE id = $5
            RETURNING id, name, owner_id, description, color, created_at, updated_at
            "#,
        )
        .bind(&normalized_name)
        .bind(calendar.description())
        .bind(calendar.color())
        .bind(now)
        .bind(calendar.id())
        .fetch_one(&*self.pool)
        .await
        .map_err(|e| DomainError::database_error(format!("Failed to update calendar: {}", e)))?;

        // Build the Calendar object using its with_id constructor
        let result = Calendar::with_id(
            row.get("id"),
            row.get("name"),
            row.get("owner_id"),
            row.get("description"),
            row.get("color"),
            row.get("created_at"),
            row.get("updated_at"),
        )
        .map_err(|e| {
            DomainError::database_error(format!("Failed to create calendar object: {}", e))
        })?;

        Ok(result)
    }

    async fn delete_calendar(&self, id: &Uuid) -> CalendarRepositoryResult<()> {
        sqlx::query(
            r#"
            DELETE FROM caldav.calendars
            WHERE id = $1
            "#,
        )
        .bind(id)
        .execute(&*self.pool)
        .await
        .map_err(|e| DomainError::database_error(format!("Failed to delete calendar: {}", e)))?;

        Ok(())
    }

    async fn find_calendar_by_id(&self, id: &Uuid) -> CalendarRepositoryResult<Calendar> {
        let row = sqlx::query(
            r#"
            SELECT id, name, owner_id, description, color, created_at, updated_at
            FROM caldav.calendars
            WHERE id = $1
            "#,
        )
        .bind(id)
        .fetch_optional(&*self.pool)
        .await
        .map_err(|e| DomainError::database_error(format!("Failed to get calendar by id: {}", e)))?
        .ok_or_else(|| DomainError::not_found("Calendar", id.to_string()))?;

        let calendar = Calendar::with_id(
            row.get("id"),
            row.get("name"),
            row.get("owner_id"),
            row.get("description"),
            row.get("color"),
            row.get("created_at"),
            row.get("updated_at"),
        )
        .map_err(|e| {
            DomainError::database_error(format!("Failed to create calendar object: {}", e))
        })?;

        Ok(calendar)
    }

    async fn find_calendars_by_ids(&self, ids: &[Uuid]) -> CalendarRepositoryResult<Vec<Calendar>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            r#"
            SELECT id, name, owner_id, description, color, created_at, updated_at
            FROM caldav.calendars
            WHERE id = ANY($1)
            "#,
        )
        .bind(ids)
        .fetch_all(&*self.pool)
        .await
        .map_err(|e| {
            DomainError::database_error(format!("Failed to get calendars by ids: {}", e))
        })?;

        rows.iter()
            .map(|row| {
                Calendar::with_id(
                    row.get("id"),
                    row.get("name"),
                    row.get("owner_id"),
                    row.get("description"),
                    row.get("color"),
                    row.get("created_at"),
                    row.get("updated_at"),
                )
                .map_err(|e| {
                    DomainError::database_error(format!("Failed to create calendar object: {}", e))
                })
            })
            .collect()
    }

    async fn list_calendars_by_owner(
        &self,
        owner_id: Uuid,
    ) -> CalendarRepositoryResult<Vec<Calendar>> {
        let rows = sqlx::query(
            r#"
            SELECT id, name, owner_id, description, color, created_at, updated_at
            FROM caldav.calendars
            WHERE owner_id = $1
            ORDER BY name
            "#,
        )
        .bind(owner_id)
        .fetch_all(&*self.pool)
        .await
        .map_err(|e| {
            DomainError::database_error(format!("Failed to get calendars by owner: {}", e))
        })?;

        let mut calendars = Vec::with_capacity(rows.len());
        for row in rows {
            let calendar = Calendar::with_id(
                row.get("id"),
                row.get("name"),
                row.get("owner_id"),
                row.get("description"),
                row.get("color"),
                row.get("created_at"),
                row.get("updated_at"),
            )
            .map_err(|e| {
                DomainError::database_error(format!("Failed to create calendar object: {}", e))
            })?;
            calendars.push(calendar);
        }

        Ok(calendars)
    }

    async fn find_calendar_by_name_and_owner(
        &self,
        name: &str,
        owner_id: Uuid,
    ) -> CalendarRepositoryResult<Calendar> {
        let row = sqlx::query(
            r#"
            SELECT id, name, owner_id, description, color, created_at, updated_at
            FROM caldav.calendars
            WHERE name = $1 AND owner_id = $2
            "#,
        )
        .bind(name)
        .bind(owner_id)
        .fetch_optional(&*self.pool)
        .await
        .map_err(|e| {
            DomainError::database_error(format!("Failed to find calendar by name and owner: {}", e))
        })?
        .ok_or_else(|| {
            DomainError::not_found("Calendar", format!("{} (owned by {})", name, owner_id))
        })?;

        let calendar = Calendar::with_id(
            row.get("id"),
            row.get("name"),
            row.get("owner_id"),
            row.get("description"),
            row.get("color"),
            row.get("created_at"),
            row.get("updated_at"),
        )
        .map_err(|e| {
            DomainError::database_error(format!("Failed to create calendar object: {}", e))
        })?;

        Ok(calendar)
    }

    async fn get_calendar_property(
        &self,
        calendar_id: &Uuid,
        property_name: &str,
    ) -> CalendarRepositoryResult<Option<String>> {
        let row = sqlx::query(
            r#"
            SELECT value
            FROM caldav.calendar_properties
            WHERE calendar_id = $1 AND name = $2
            "#,
        )
        .bind(calendar_id)
        .bind(property_name)
        .fetch_optional(&*self.pool)
        .await
        .map_err(|e| {
            DomainError::database_error(format!("Failed to get calendar property: {}", e))
        })?;

        Ok(row.map(|r| r.get("value")))
    }

    async fn set_calendar_property(
        &self,
        calendar_id: &Uuid,
        property_name: &str,
        property_value: &str,
    ) -> CalendarRepositoryResult<()> {
        sqlx::query(
            r#"
            INSERT INTO caldav.calendar_properties (calendar_id, name, value)
            VALUES ($1, $2, $3)
            ON CONFLICT (calendar_id, name) DO UPDATE SET value = $3
            "#,
        )
        .bind(calendar_id)
        .bind(property_name)
        .bind(property_value)
        .execute(&*self.pool)
        .await
        .map_err(|e| {
            DomainError::database_error(format!("Failed to set calendar property: {}", e))
        })?;

        Ok(())
    }

    async fn remove_calendar_property(
        &self,
        calendar_id: &Uuid,
        property_name: &str,
    ) -> CalendarRepositoryResult<()> {
        sqlx::query(
            r#"
            DELETE FROM caldav.calendar_properties
            WHERE calendar_id = $1 AND name = $2
            "#,
        )
        .bind(calendar_id)
        .bind(property_name)
        .execute(&*self.pool)
        .await
        .map_err(|e| {
            DomainError::database_error(format!("Failed to remove calendar property: {}", e))
        })?;

        Ok(())
    }

    async fn get_calendar_properties(
        &self,
        calendar_id: &Uuid,
    ) -> CalendarRepositoryResult<std::collections::HashMap<String, String>> {
        let rows = sqlx::query(
            r#"
            SELECT name, value
            FROM caldav.calendar_properties
            WHERE calendar_id = $1
            "#,
        )
        .bind(calendar_id)
        .fetch_all(&*self.pool)
        .await
        .map_err(|e| {
            DomainError::database_error(format!("Failed to get calendar properties: {}", e))
        })?;

        let mut properties = std::collections::HashMap::with_capacity(rows.len());
        for row in rows {
            properties.insert(row.get("name"), row.get("value"));
        }

        Ok(properties)
    }
}

#[cfg(feature = "integration_tests")]
// Same as every other `integration_tests` module in this repo: with the feature
// on, CI's `cargo test --tests` builds the lib as a plain DEPENDENCY of the
// `tests/` binaries, so these `#[tokio::test]` functions are never collected
// and the helpers look unused. `-D warnings` turns that into a failed build.
#[allow(dead_code)]
mod ctag_integration_tests {
    //! The half the Hurl scenario cannot test.
    //!
    //! `tests/api/dav_ctag_maintained.hurl` walks the doors — CalDAV PUT,
    //! DELETE, REST — and proves the tag MOVES. It cannot prove the trigger
    //! computes the RIGHT value, because that needs SQL.
    //!
    //! This asserts the property that justified a hash over a bumped
    //! timestamp: the stored tag is reproducible. The derived expression below
    //! is the one the picked commits ran per PROPFIND, and
    //! `20261223120000_ctag_maintained_by_trigger.sql` relocates it to write
    //! time — so the two must agree for the same data, and a consistency job
    //! could make the same comparison.
    //!
    //! Fixtures are scoped PER TEST — own calendar id, own cleanup — because
    //! these modules run concurrently against one Postgres (AGENTS.md § DB
    //! integration tests share one database). Nothing here reads a value
    //! derived from rows it does not own.
    // Imported inside the test rather than at module scope: `#[tokio::test]`
    // expands to `#[test]`, which a non-test lib build strips, leaving
    // module-level imports with no user — and `-D warnings` makes an unused
    // import a failed build. The sibling modules get away with module scope
    // because their fixture HELPERS are plain `fn`s that keep using them.

    /// The expression the picked commits computed per PROPFIND, kept here as
    /// the independent witness. If the migration's copy and this one ever
    /// disagree, that disagreement is the point of the test.
    const DERIVED: &str = r#"
        SELECT
                   md5(
                   c.updated_at::text || '|' || coalesce(c.color, '') || '|' ||
                   coalesce((
                   SELECT count(*)::text || ':' || coalesce(string_agg(
                   e.id::text || '/' || coalesce(e.etag, '') || '/' || e.updated_at::text,
                   ',' ORDER BY e.id), '')
                   FROM caldav.calendar_events e WHERE e.calendar_id = c.id
                   ), '') || '|' ||
                   coalesce((
                   SELECT count(*)::text || ':' || coalesce(string_agg(
                   t.id::text || '/' || t.updated_at::text || '/' || md5(coalesce(t.ical_data, '')),
                   ',' ORDER BY t.id), '')
                   FROM caldav.calendar_todos t WHERE t.calendar_id = c.id
                   ), '')
                   )
            AS ctag
        FROM caldav.calendars c
        WHERE c.id = $1
    "#;

    #[tokio::test]
    async fn ctag_matches_the_derived_expression() {
        use crate::integration_test_support::test_db_url;
        use sqlx::Row;
        use sqlx::postgres::PgPoolOptions;
        use uuid::Uuid;

        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&test_db_url())
            .await
            .expect("test database on 5433");

        let owner = Uuid::new_v4();
        let cal = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO auth.users (id, username, email, password_hash, role) \
             VALUES ($1, $2, $3, 'x', 'user')",
        )
        .bind(owner)
        .bind(format!("ctag-{owner}"))
        .bind(format!("ctag-{owner}@example.invalid"))
        .execute(&pool)
        .await
        .expect("seed user");

        sqlx::query("INSERT INTO caldav.calendars (id, name, owner_id) VALUES ($1, $2, $3)")
            .bind(cal)
            .bind("ctag-differential")
            .bind(owner)
            .execute(&pool)
            .await
            .expect("seed calendar");

        // After each mutation the stored tag must equal the derived one. The
        // empty collection is checked too: a trigger that only fires on
        // members would leave the schema default '0' here.
        for step in ["empty", "one event", "two events", "one deleted"] {
            match step {
                "one event" | "two events" => {
                    sqlx::query(
                        "INSERT INTO caldav.calendar_events \
                         (id, calendar_id, ical_uid, summary, start_time, end_time, ical_data) \
                         VALUES ($1, $2, $3, 'probe', NOW(), NOW(), 'BEGIN:VEVENT\nEND:VEVENT')",
                    )
                    .bind(Uuid::new_v4())
                    .bind(cal)
                    .bind(Uuid::new_v4().to_string())
                    .execute(&pool)
                    .await
                    .expect("insert event");
                }
                "one deleted" => {
                    sqlx::query(
                        "DELETE FROM caldav.calendar_events WHERE id = \
                         (SELECT id FROM caldav.calendar_events WHERE calendar_id = $1 LIMIT 1)",
                    )
                    .bind(cal)
                    .execute(&pool)
                    .await
                    .expect("delete event");
                }
                _ => {}
            }

            let stored: String = sqlx::query("SELECT ctag FROM caldav.calendars WHERE id = $1")
                .bind(cal)
                .fetch_one(&pool)
                .await
                .expect("read stored ctag")
                .get("ctag");

            let derived: String = sqlx::query(DERIVED)
                .bind(cal)
                .fetch_one(&pool)
                .await
                .expect("compute derived ctag")
                .get("ctag");

            assert_eq!(
                stored, derived,
                "stored ctag diverged from the derived expression after {step} — \
                 the trigger fired with a different definition, or did not fire"
            );
            assert_ne!(stored, "0", "still the schema default after {step}");
        }

        sqlx::query("DELETE FROM caldav.calendar_events WHERE calendar_id = $1")
            .bind(cal)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM caldav.calendars WHERE id = $1")
            .bind(cal)
            .execute(&pool)
            .await
            .ok();
        sqlx::query("DELETE FROM auth.users WHERE id = $1")
            .bind(owner)
            .execute(&pool)
            .await
            .ok();
    }
}
