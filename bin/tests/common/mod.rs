use std::path::PathBuf;

pub fn subspace_binary() -> PathBuf {
    std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(format!("subspace{}", std::env::consts::EXE_SUFFIX))
}
