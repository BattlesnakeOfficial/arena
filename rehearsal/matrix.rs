async fn recovery_runner(pool: &PgPool, control: bool) {
    let name: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await
        .unwrap();
    let mut url = url::Url::parse(&std::env::var("DATABASE_URL").unwrap()).unwrap();
    url.set_path(&name);
    let mut command = Command::new(std::env::var("RECOVERY_RUNNER").unwrap());
    command
        .args([
            "--ignored",
            "--exact",
            "state::recovery_boot",
            "--nocapture",
        ])
        .env("RECOVERY_DATABASE_URL", url.as_str());
    if control {
        command.env("SERVING_MIGRATIONS", std::env::var("ARCHIVE").unwrap());
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("recovery-boot-verified"));
}

#[sqlx::test(migrations = false)]
async fn recovery_matrix(pool: PgPool) {
    let prefix: usize = std::env::var("PREFIX").unwrap().parse().unwrap();
    let control = std::env::var("CONTROL").unwrap() == "true";
    seed(&pool).await;
    let original = preserved(&pool).await;
    let reference = catalog(&pool).await;
    historical(&BRIDGE[..prefix])
        .await
        .run(&pool)
        .await
        .unwrap();
    assert_eq!(ledger(&pool).await, expected(prefix));
    let names: &[&str] = match prefix {
        1 => &[LEGACY],
        2 => &[PRIMARY, LEGACY],
        3 => &[PRIMARY],
        _ => panic!("invalid migration boundary"),
    };
    trigger_set(&pool, names).await;
    let before = snapshot(&pool).await;
    let schema = catalog(&pool).await;
    observe(&pool).await;
    recovery_runner(&pool, control).await;
    assert_eq!(preserved(&pool).await, original);
    if control {
        assert_eq!(before, snapshot(&pool).await);
        assert_eq!(schema, catalog(&pool).await);
        trigger_set(&pool, names).await;
        effects(&pool, 3).await;
        return;
    }
    effects(&pool, prefix).await;
    let settled = snapshot(&pool).await;
    for (v, row) in before {
        assert_eq!(settled[&v], row);
    }
    assert_eq!(reference, catalog(&pool).await);
    complete(&pool).await;
    recovery_runner(&pool, false).await;
    effects(&pool, 3).await;
    assert_eq!(settled, snapshot(&pool).await);
    assert_eq!(preserved(&pool).await, original);
    complete(&pool).await;
    for _ in 0..2 {
        repeat(&pool, Runner::Helper).await;
        assert_eq!(preserved(&pool).await, original);
    }
}
