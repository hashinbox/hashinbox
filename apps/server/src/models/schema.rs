//! Diesel's view of `init.sql`, written by hand to match it; `Db::migrate`
//! executes that file, nothing here creates a table.

diesel::table! {
    organization (id) {
        id -> Text,
        name -> Text,
        created_at -> BigInt,
    }
}

diesel::table! {
    block (org_id, id) {
        org_id -> Text,
        id -> Text,
        chain -> Text,
        network -> Text,
        position -> BigInt,
        height -> BigInt,
        hash -> Binary,
        parent -> Nullable<Text>,
        parent_position -> Nullable<BigInt>,
        parent_hash -> Nullable<Binary>,
        timestamp -> Nullable<BigInt>,
    }
}

diesel::table! {
    #[sql_name = "transaction"]
    transactions (org_id, id) {
        org_id -> Text,
        id -> Text,
        block -> Nullable<Text>,
        chain -> Text,
        network -> Text,
        txid -> Text,
        order -> Nullable<BigInt>,
        state -> Integer,
        reason -> Nullable<Text>,
        bytes -> Binary,
        broadcasted_at -> Nullable<BigInt>,
        position -> Nullable<BigInt>,
    }
}

diesel::table! {
    leg (org_id, id) {
        org_id -> Text,
        id -> Text,
        block -> Nullable<Text>,
        transaction -> Nullable<Text>,
        leg_index -> BigInt,
        kind -> Integer,
        address -> Text,
        asset -> Text,
        amount -> dsql::sql_types::Amount,
        coin_txid -> Nullable<Text>,
        coin_index -> Nullable<BigInt>,
        wallet_index_id -> Text,
        position -> Nullable<BigInt>,
        seq -> Nullable<BigInt>,
        total -> Nullable<dsql::sql_types::Amount>,
        total_received -> Nullable<dsql::sql_types::Amount>,
        total_sent -> Nullable<dsql::sql_types::Amount>,
        archived_at -> Nullable<BigInt>,
        amount_usd -> Nullable<dsql::sql_types::Amount>,
        total_received_usd -> Nullable<dsql::sql_types::Amount>,
        total_sent_usd -> Nullable<dsql::sql_types::Amount>,
    }
}

diesel::table! {
    wallet (org_id, id) {
        org_id -> Text,
        id -> Text,
        chain -> Text,
        network -> Text,
        address -> Text,
        curve -> Nullable<Text>,
        secret -> Nullable<Binary>,
        tags -> Text,
        external_id -> Nullable<Text>,
    }
}

diesel::table! {
    wallet_index (org_id, id) {
        org_id -> Text,
        id -> Text,
        wallet_id -> Text,
        asset -> Text,
        requested_from -> BigInt,
        birthday -> BigInt,
        indexed_at -> Nullable<BigInt>,
        state -> Integer,
        reason -> Nullable<Text>,
    }
}

diesel::table! {
    network (org_id, chain, name) {
        org_id -> Text,
        chain -> Text,
        #[sql_name = "network"]
        name -> Text,
        chain_id -> Nullable<Text>,
        testnet -> Bool,
        enabled -> Bool,
        block_time_ms -> BigInt,
        confirmations -> BigInt,
        max_depth -> Nullable<BigInt>,
        explorer_address -> Nullable<Text>,
        explorer_transaction -> Nullable<Text>,
        settings -> Text,
    }
}

diesel::table! {
    network_asset (org_id, chain, network, asset) {
        org_id -> Text,
        chain -> Text,
        network -> Text,
        asset -> Text,
        kind -> Text,
        contract -> Nullable<Text>,
        ticker -> Text,
        decimals -> BigInt,
        display_decimals -> Nullable<BigInt>,
    }
}

diesel::table! {
    network_index (org_id, chain, network) {
        org_id -> Text,
        chain -> Text,
        network -> Text,
        tip -> BigInt,
        confirmed -> BigInt,
        indexed -> Nullable<BigInt>,
        checked_at -> Nullable<BigInt>,
        blocks -> BigInt,
        reorgs -> BigInt,
        failures -> BigInt,
    }
}

diesel::table! {
    /// Read-only view `transaction_with_legs`: a `transaction` row and its
    /// legs as a JSON array.
    transaction_with_legs (org_id, id) {
        org_id -> Text,
        id -> Text,
        block -> Nullable<Text>,
        chain -> Text,
        network -> Text,
        txid -> Text,
        order -> Nullable<BigInt>,
        state -> Integer,
        reason -> Nullable<Text>,
        bytes -> Binary,
        broadcasted_at -> Nullable<BigInt>,
        position -> Nullable<BigInt>,
        legs -> Text,
    }
}

diesel::table! {
    /// Read-only view `wallet_index_with_balance`: a `wallet_index` row with
    /// its wallet's chain, network, address and tags, progress and balances.
    wallet_index_with_balance (org_id, id) {
        org_id -> Text,
        id -> Text,
        wallet_id -> Text,
        asset -> Text,
        requested_from -> BigInt,
        birthday -> BigInt,
        indexed_at -> Nullable<BigInt>,
        state -> Integer,
        reason -> Nullable<Text>,
        chain -> Text,
        network -> Text,
        address -> Text,
        tags -> Text,
        keyed -> Bool,
        indexed_through -> Nullable<BigInt>,
        behind_tip -> Nullable<BigInt>,
        finality_at -> Nullable<BigInt>,
        balance_confirmed -> Nullable<dsql::sql_types::Amount>,
        balance_confirmed_received -> Nullable<dsql::sql_types::Amount>,
        balance_confirmed_sent -> Nullable<dsql::sql_types::Amount>,
        balance_confirmed_received_usd -> Nullable<dsql::sql_types::Amount>,
        balance_confirmed_sent_usd -> Nullable<dsql::sql_types::Amount>,
        balance_confirmed_spendable -> Nullable<dsql::sql_types::Amount>,
        balance_pending -> Nullable<dsql::sql_types::Amount>,
    }
}

diesel::table! {
    q (id) {
        id -> BigInt,
        org_id -> Nullable<Text>,
        topic -> Text,
        kind -> Text,
        status -> Integer,
        run_at -> BigInt,
        deadline -> Nullable<BigInt>,
        attempts -> Integer,
        reason -> Nullable<Text>,
        input -> Text,
        state -> Nullable<Text>,
        created_at -> BigInt,
        updated_at -> BigInt,
    }
}

diesel::table! {
    network_endpoint (id) {
        id -> BigInt,
        org_id -> Text,
        chain -> Text,
        network -> Text,
        url -> Text,
        position -> BigInt,
    }
}

diesel::table! {
    network_endpoint_stats (endpoint_id) {
        endpoint_id -> BigInt,
        calls -> BigInt,
        failed_calls -> BigInt,
        updated_at -> BigInt,
    }
}

diesel::table! {
    /// Read-only view `network_state`: a `network` row, and its assets,
    /// routes, index and nodes as JSON.
    network_state (org_id, chain, network) {
        org_id -> Text,
        chain -> Text,
        network -> Text,
        chain_id -> Nullable<Text>,
        testnet -> Bool,
        enabled -> Bool,
        block_time_ms -> BigInt,
        confirmations -> BigInt,
        max_depth -> Nullable<BigInt>,
        explorer_address -> Nullable<Text>,
        explorer_transaction -> Nullable<Text>,
        settings -> Text,
        assets -> Text,
        routes -> Text,
        index -> Nullable<Text>,
        endpoints -> Text,
    }
}

diesel::table! {
    network_endpoint_route (endpoint_id, method) {
        endpoint_id -> BigInt,
        method -> Text,
    }
}

diesel::table! {
    network_endpoint_failure (id) {
        id -> BigInt,
        endpoint_id -> BigInt,
        at -> BigInt,
        kind -> Text,
        message -> Text,
    }
}

diesel::table! {
    log (id) {
        id -> BigInt,
        at -> BigInt,
        level -> Text,
        target -> Text,
        message -> Nullable<Text>,
        fields -> Text,
        chain -> Nullable<Text>,
        network -> Nullable<Text>,
        job_id -> Nullable<BigInt>,
        wallet_id -> Nullable<Text>,
        transaction_id -> Nullable<Text>,
        trigger_id -> Nullable<Text>,
        market -> Nullable<Text>,
        org_id -> Nullable<Text>,
    }
}

diesel::table! {
    #[sql_name = "trigger"]
    triggers (org_id, id) {
        org_id -> Text,
        id -> Text,
        chain -> Text,
        network -> Text,
        group_id -> Text,
        selector -> Text,
        filter -> Nullable<Text>,
        check -> Text,
        action -> Text,
        enabled -> Bool,
        created_at -> BigInt,
        updated_at -> BigInt,
        last_run -> Nullable<Text>,
        last_round -> Nullable<Text>,
    }
}

diesel::table! {
    transaction_index (org_id, id) {
        org_id -> Text,
        id -> Text,
        chain -> Text,
        network -> Text,
        txid -> Text,
        broadcasted_at -> BigInt,
        expires_height -> Nullable<BigInt>,
        indexed_at -> Nullable<BigInt>,
        found_at -> Nullable<BigInt>,
        state -> Integer,
        reason -> Nullable<Text>,
    }
}

diesel::table! {
    trigger_run (org_id, id) {
        org_id -> Text,
        id -> Text,
        trigger -> Text,
        started_at -> BigInt,
        jobs -> Text,
        stats -> Text,
    }
}

diesel::table! {
    /// Read-only view `trigger_run_with_jobs`: each run with each send job it
    /// queued (`position` in the order queued), the job as it is now; NULL
    /// job parts when no longer kept, one row of NULLs for a run that queued
    /// none.
    trigger_run_with_jobs (org_id, run, position) {
        org_id -> Text,
        run -> Text,
        trigger -> Text,
        started_at -> BigInt,
        stats -> Text,
        position -> Nullable<BigInt>,
        job -> Nullable<BigInt>,
        status -> Nullable<Integer>,
        reason -> Nullable<Text>,
    }
}

diesel::table! {
    market (name) {
        name -> Text,
        feed -> Bool,
        updated_at -> BigInt,
    }
}

diesel::table! {
    market_candle_1h (market, asset, start) {
        market -> Text,
        asset -> Text,
        start -> BigInt,
        open -> dsql::sql_types::Amount,
        high -> dsql::sql_types::Amount,
        low -> dsql::sql_types::Amount,
        close -> dsql::sql_types::Amount,
        updated_at -> BigInt,
    }
}

diesel::table! {
    #[sql_name = "user"]
    users (id) {
        id -> Text,
        email -> Text,
        name -> Text,
        password_hash -> Nullable<Text>,
        recovery_hash -> Nullable<Text>,
        scopes -> Text,
        session_secret -> Binary,
        invalidated_at -> Nullable<BigInt>,
        disabled_at -> Nullable<BigInt>,
        created_at -> BigInt,
    }
}

diesel::table! {
    organization_user (org_id, user_id) {
        org_id -> Text,
        user_id -> Text,
        scopes -> Text,
        disabled_at -> Nullable<BigInt>,
        created_at -> BigInt,
    }
}

diesel::table! {
    user_key (id) {
        id -> Text,
        org_id -> Text,
        user_id -> Text,
        name -> Text,
        secret_hash -> Binary,
        secret -> Text,
        scopes -> Text,
        created_at -> BigInt,
        expires_at -> Nullable<BigInt>,
        invalidated_at -> Nullable<BigInt>,
        revoked_at -> Nullable<BigInt>,
        last_used_at -> Nullable<BigInt>,
    }
}

diesel::table! {
    user_2fa (user_id) {
        user_id -> Text,
        secret -> Binary,
        confirmed_at -> Nullable<BigInt>,
        last_step -> Nullable<BigInt>,
        created_at -> BigInt,
    }
}

diesel::table! {
    setting (org_id, key) {
        org_id -> Text,
        key -> Text,
        value -> Text,
        public -> Bool,
        updated_at -> BigInt,
    }
}

diesel::joinable!(network_endpoint_route -> network_endpoint (endpoint_id));
diesel::joinable!(network_endpoint_failure -> network_endpoint (endpoint_id));
diesel::joinable!(user_key -> users (user_id));
diesel::joinable!(organization_user -> users (user_id));
diesel::joinable!(organization_user -> organization (org_id));

diesel::allow_tables_to_appear_in_same_query!(
    organization,
    block,
    transactions,
    transaction_index,
    network_index,
    leg,
    wallet,
    wallet_index,
    triggers,
    trigger_run,
    network_endpoint,
    network_endpoint_route,
    network_endpoint_failure,
    network_endpoint_stats,
    log,
    market,
    market_candle_1h,
    q,
    wallet_index_with_balance,
    transaction_with_legs,
    trigger_run_with_jobs,
    user_key,
    users,
    organization_user
);
