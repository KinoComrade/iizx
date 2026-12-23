use poise::serenity_prelude as serenity;
use rusqlite::{params, Connection, OptionalExtension};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

// ---- Tweak these ----
const ROLES: [&str; 5] = ["Blessed", "Twice Blessed", "Thrice Blessed", "Exalted", "Ascended"];
const BASE_COST: i64 = 500;
const DAILY: i64 = 100;
const CHAT_REWARD: i64 = 5;
const CHAT_COOLDOWN: i64 = 60;

struct Data {
    db: Mutex<Connection>,
}
type Error = Box<dyn std::error::Error + Send + Sync>;
type Context<'a> = poise::Context<'a, Data, Error>;

struct User {
    balance: i64,
    level: i64,
    given: u32,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

/// Cost doubles with each blessing the blesser has already given.
fn cost(given: u32) -> i64 {
    2i64.checked_pow(given)
        .and_then(|m| m.checked_mul(BASE_COST))
        .unwrap_or(i64::MAX)
}

fn open_db() -> rusqlite::Result<Connection> {
    let db = Connection::open("dabloons.db")?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS users (
            guild INTEGER, user INTEGER,
            balance INTEGER NOT NULL DEFAULT 0,
            level INTEGER NOT NULL DEFAULT 0,
            given INTEGER NOT NULL DEFAULT 0,
            last_daily INTEGER NOT NULL DEFAULT 0,
            last_chat INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (guild, user));
         CREATE TABLE IF NOT EXISTS blessings (
            guild INTEGER, giver INTEGER, receiver INTEGER, at INTEGER,
            PRIMARY KEY (guild, giver, receiver));",
    )?;
    Ok(db)
}

fn load(db: &Connection, g: i64, u: i64) -> rusqlite::Result<User> {
    db.execute("INSERT OR IGNORE INTO users (guild, user) VALUES (?1, ?2)", params![g, u])?;
    db.query_row(
        "SELECT balance, level, given FROM users WHERE guild = ?1 AND user = ?2",
        params![g, u],
        |r| Ok(User { balance: r.get(0)?, level: r.get(1)?, given: r.get(2)? }),
    )
}

fn ids(ctx: Context<'_>, user: serenity::UserId) -> (i64, i64) {
    (ctx.guild_id().unwrap().get() as i64, user.get() as i64)
}

/// Gives the member every role up to `level`, creating missing roles.
async fn grant_roles(ctx: Context<'_>, user: serenity::UserId, level: i64) -> Result<(), Error> {
    let guild = ctx.guild_id().unwrap();
    let existing = guild.roles(ctx.http()).await?;
    for name in ROLES.iter().take(level as usize) {
        let role = match existing.values().find(|r| r.name == *name) {
            Some(r) => r.id,
            None => guild.create_role(ctx.http(), serenity::EditRole::new().name(*name)).await?.id,
        };
        ctx.http().add_member_role(guild, user, role, Some("Blessing")).await?;
    }
    Ok(())
}

/// Check your (or someone's) level and dabloons
#[poise::command(slash_command, guild_only)]
async fn profile(ctx: Context<'_>, user: Option<serenity::User>) -> Result<(), Error> {
    let user = user.unwrap_or_else(|| ctx.author().clone());
    let (g, u) = ids(ctx, user.id);
    let p = load(&ctx.data().db.lock().unwrap(), g, u)?;
    ctx.say(format!(
        "**{}**: level {}, {} dabloons. Their next blessing costs {}.",
        user.name, p.level, p.balance, cost(p.given)
    ))
    .await?;
    Ok(())
}

/// Claim your daily dabloons
#[poise::command(slash_command, guild_only)]
async fn daily(ctx: Context<'_>) -> Result<(), Error> {
    let (g, u) = ids(ctx, ctx.author().id);
    let claimed = {
        let db = ctx.data().db.lock().unwrap();
        load(&db, g, u)?;
        db.execute(
            "UPDATE users SET balance = balance + ?3, last_daily = ?4
             WHERE guild = ?1 AND user = ?2 AND last_daily <= ?4 - 86400",
            params![g, u, DAILY, now()],
        )? == 1
    };
    let msg = if claimed {
        format!("You got {DAILY} dabloons.")
    } else {
        "You already claimed in the last 24 hours.".to_string()
    };
    ctx.say(msg).await?;
    Ok(())
}

/// Does all checks and writes in one transaction. Returns (new level, price).
fn do_bless(db: &mut Connection, g: i64, from: i64, to: i64) -> Result<(i64, i64), Error> {
    let tx = db.transaction()?;
    let giver = load(&tx, g, from)?;
    let target = load(&tx, g, to)?;
    let price = cost(giver.given);

    if giver.level == 0 {
        return Err("Only the blessed can bless others.".into());
    }
    if target.level >= giver.level {
        return Err("You can only bless someone with a lower level than you.".into());
    }
    let repeat = tx
        .query_row(
            "SELECT 1 FROM blessings WHERE guild = ?1 AND giver = ?2 AND receiver = ?3",
            params![g, from, to],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if repeat {
        return Err("You have already blessed this person.".into());
    }
    if giver.balance < price {
        return Err(format!("You need {price} dabloons, you have {}.", giver.balance).into());
    }

    tx.execute(
        "UPDATE users SET balance = balance - ?3, given = given + 1 WHERE guild = ?1 AND user = ?2",
        params![g, from, price],
    )?;
    tx.execute("UPDATE users SET level = level + 1 WHERE guild = ?1 AND user = ?2", params![g, to])?;
    tx.execute("INSERT INTO blessings VALUES (?1, ?2, ?3, ?4)", params![g, from, to, now()])?;
    tx.commit()?;
    Ok((target.level + 1, price))
}

/// Spend dabloons to raise someone's level
#[poise::command(slash_command, guild_only)]
async fn bless(ctx: Context<'_>, user: serenity::User) -> Result<(), Error> {
    if user.bot || user.id == ctx.author().id {
        ctx.say("You can't bless yourself or a bot.").await?;
        return Ok(());
    }
    ctx.defer().await?;
    let (g, from) = ids(ctx, ctx.author().id);
    let result = do_bless(&mut ctx.data().db.lock().unwrap(), g, from, user.id.get() as i64);
    match result {
        Ok((level, price)) => {
            ctx.say(format!("✨ <@{}> is now level {level}! ({price} dabloons spent)", user.id)).await?;
            if grant_roles(ctx, user.id, level).await.is_err() {
                ctx.say("Level saved, but I couldn't add the role. Check my Manage Roles permission and role order, then run /syncroles.").await?;
            }
        }
        Err(e) => {
            ctx.say(e.to_string()).await?;
        }
    }
    Ok(())
}

/// Re-apply your blessing roles
#[poise::command(slash_command, guild_only)]
async fn syncroles(ctx: Context<'_>) -> Result<(), Error> {
    ctx.defer().await?;
    let (g, u) = ids(ctx, ctx.author().id);
    let level = load(&ctx.data().db.lock().unwrap(), g, u)?.level;
    grant_roles(ctx, ctx.author().id, level).await?;
    ctx.say("Roles synced.").await?;
    Ok(())
}

/// Admin: make someone a founding blessed member
#[poise::command(slash_command, guild_only, required_permissions = "ADMINISTRATOR", default_member_permissions = "ADMINISTRATOR")]
async fn anoint(
    ctx: Context<'_>,
    user: serenity::User,
    #[min = 1]
    #[max = 5]
    level: i64,
) -> Result<(), Error> {
    ctx.defer().await?;
    let (g, u) = ids(ctx, user.id);
    {
        let db = ctx.data().db.lock().unwrap();
        load(&db, g, u)?;
        db.execute("UPDATE users SET level = MAX(level, ?3) WHERE guild = ?1 AND user = ?2", params![g, u, level])?;
    }
    grant_roles(ctx, user.id, level).await?;
    ctx.say(format!("<@{}> has been anointed.", user.id)).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    dotenvy::dotenv().ok(); // reads .env from the project root
    let token = std::env::var("DISCORD_TOKEN")?;
    let data = Data { db: Mutex::new(open_db()?) };

    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            commands: vec![profile(), daily(), bless(), syncroles(), anoint()],
            event_handler: |_ctx, event, _framework, data| {
                Box::pin(async move {
                    // Earn dabloons by chatting, with a cooldown to limit spam.
                    if let serenity::FullEvent::Message { new_message: m } = event {
                        if let (false, Some(guild)) = (m.author.bot, m.guild_id) {
                            let (g, u) = (guild.get() as i64, m.author.id.get() as i64);
                            let db = data.db.lock().unwrap();
                            load(&db, g, u)?;
                            db.execute(
                                "UPDATE users SET balance = balance + ?3, last_chat = ?4
                                 WHERE guild = ?1 AND user = ?2 AND last_chat <= ?4 - ?5",
                                params![g, u, CHAT_REWARD, now(), CHAT_COOLDOWN],
                            )?;
                        }
                    }
                    Ok(())
                })
            },
            ..Default::default()
        })
        .setup(|ctx, _ready, framework| {
            Box::pin(async move {
                println!("iizx is online!");
                poise::builtins::register_globally(ctx, &framework.options().commands).await?;
                Ok(data)
            })
        })
        .build();

    let intents = serenity::GatewayIntents::GUILDS | serenity::GatewayIntents::GUILD_MESSAGES;
    serenity::ClientBuilder::new(token, intents)
        .framework(framework)
        .await?
        .start()
        .await?;
    Ok(())
}