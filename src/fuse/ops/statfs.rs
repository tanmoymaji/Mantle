use crate::fuse::MantleFS;
use fuser::{ReplyStatfs, Request};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;

pub fn statfs(fs: &mut MantleFS, _req: &Request, _ino: u64, reply: ReplyStatfs) {
    let root = fs.layer_m.read().backend_root.clone();
    let Ok(c_path) = CString::new(root.as_os_str().as_bytes()) else {
        reply.error(libc::EINVAL);
        return;
    };

    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 {
        let errno = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        reply.error(errno);
        return;
    }

    reply.statfs(
        st.f_blocks,
        st.f_bfree,
        st.f_bavail,
        st.f_files,
        st.f_ffree,
        st.f_bsize as u32,
        st.f_namemax as u32,
        st.f_frsize as u32,
    );
}
