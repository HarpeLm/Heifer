
#[cfg(test)]
mod probe {
    /// What Windows gives of an AVIF on this machine.
    #[test]
    fn an_avif_here() {
        let _com = glint_win::com::mta();
        let path = std::path::PathBuf::from(std::env::var_os("PROBE").expect("a picture"));
        println!("PROBE thumbnail: {:?}", super::from_shell(&path, 1600, false).map(|p| (p.width, p.height)));
        println!("PROBE codecs: {:?}", crate::shell::decoded(&path).map(|d| d.own));
    }
}
