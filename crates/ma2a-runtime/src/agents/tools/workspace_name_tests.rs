use super::super::{destination, existing, prepare_destination};

#[tokio::test(flavor = "current_thread")]
async fn windows_invalid_characters_are_refused_without_creating_directories()
-> Result<(), Box<dyn std::error::Error>> {
    let workspace = std::env::temp_dir().join(format!("ma2a-ws-bad-{}", std::process::id()));
    let _removed = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace)?;

    for bad in [
        "newdir/<",
        "newdir/>",
        "newdir/bad\"name",
        "newdir/bad|name",
        "newdir/bad?name",
        "newdir/bad*name",
        "newdir/bad\x01name",
        "newdir/bad\tname",
        "bad*dir/file.txt",
    ] {
        let dest_err = destination(&workspace, bad)
            .err()
            .ok_or_else(|| format!("{bad:?}: destination must fail"))?;
        assert_eq!(dest_err.code, "invalid_tool", "{bad:?}");

        let prep_err = prepare_destination(&workspace, bad)
            .await
            .err()
            .ok_or_else(|| format!("{bad:?}: prepare_destination must fail"))?;
        assert_eq!(prep_err.code, "invalid_tool", "{bad:?}");

        let existing_err = existing(&workspace, bad)
            .err()
            .ok_or_else(|| format!("{bad:?}: existing must fail"))?;
        assert_eq!(existing_err.code, "invalid_tool", "{bad:?}");

        assert!(
            !workspace.join("newdir").exists(),
            "{bad:?}: refused destination must not create parent directories"
        );
    }

    std::fs::remove_dir_all(&workspace)?;
    Ok(())
}
