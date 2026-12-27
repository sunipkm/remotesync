use super::decode::Started;
use super::gpu::{Device, Scaler};
use super::*;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

const SIZE: (u32, u32) = (1920, 1080);

/// Frames of an orange screen, from this computer's software encoder.
fn frames() -> Vec<Vec<u8>> {
    // SAFETY: this test runs alone.
    unsafe { std::env::set_var("REMOTESYNC_ENCODER", "software") };
    let enc = super::super::encode::Encoder::start(SIZE, SIZE, 30, 4000).unwrap();
    let picture = [20u8, 100, 200, 0].repeat((SIZE.0 * SIZE.1) as usize);
    let mut out = Vec::new();
    for _ in 0..60 {
        enc.push(picture.clone()).unwrap();
        while let Some(f) = enc.next(std::time::Duration::from_millis(100)).unwrap() {
            out.push(f.data);
        }
    }
    assert!(out.len() > 20, "{} frames", out.len());
    out
}

fn near(px: &[u8], what: &str) {
    println!("{what}: {px:?}");
    for (got, want) in px.iter().zip([20i32, 100, 200]) {
        assert!((i32::from(*got) - want).abs() <= 12, "{what}: {px:?}");
    }
}

/// The last picture, and that none is held back.
fn decoded(mut d: Decoder, what: &str) -> Picture {
    let (mut given, mut out, mut last) = (0, 0, None);
    let started = std::time::Instant::now();
    for f in frames() {
        given += 1;
        match d.decode(&f).unwrap() {
            Some(p) => {
                out += 1;
                last = Some(p);
            }
            None => println!("{what}: nothing out at frame {given}"),
        }
    }
    println!("{what}: {out} of {given}, {:?}", started.elapsed());
    assert!(out + 1 >= given, "{what} held {} back", given - out);
    let p: Picture = last.unwrap();
    assert_eq!(p.shown, SIZE, "{what}: {:?}", p.coded);
    p
}

#[test]
#[ignore = "uses Windows' codecs"]
fn pictures_are_decoded_in_memory() {
    let p = decoded(Decoder::new(None).unwrap(), "in memory");
    let mut window = vec![0u32; 400 * 400];
    super::super::nv12_into(
        &p.bytes().unwrap(),
        p.coded,
        p.shown,
        &mut window,
        (400, 400),
    );
    near(&window[200 * 400 + 200].to_le_bytes()[..3], "the middle");
    assert_eq!(window[0], 0, "black around it");
}

#[test]
#[ignore = "uses the GPU"]
fn pictures_are_decoded_and_scaled_on_the_gpu() {
    let _mf = Started::new().unwrap();
    let device = Device::new().unwrap();
    let p = decoded(Decoder::new(Some(&device.manager)).unwrap(), "on the GPU");
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 400,
        Height: 400,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    // SAFETY: textures of this device, the mapped one read within its
    // rows.
    unsafe {
        let (mut to, mut copy) = (None, None);
        device
            .device
            .CreateTexture2D(&desc, None, Some(&mut to))
            .unwrap();
        let staging = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        };
        device
            .device
            .CreateTexture2D(&staging, None, Some(&mut copy))
            .unwrap();
        let (to, copy): (ID3D11Texture2D, ID3D11Texture2D) = (to.unwrap(), copy.unwrap());
        Scaler::new(&device)
            .unwrap()
            .scale(&p, &to, (400, 400))
            .unwrap();
        device.context.CopyResource(&copy, &to);
        let mut map = Default::default();
        device
            .context
            .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut map))
            .unwrap();
        let at = |x: usize, y: usize| {
            let from = map
                .pData
                .cast::<u8>()
                .add(y * map.RowPitch as usize + x * 4);
            std::slice::from_raw_parts(from, 3).to_vec()
        };
        near(&at(200, 200), "the middle");
        assert_eq!(at(2, 2), [0, 0, 0], "black around it");
    }
}

/// The swap chain and the drawing from memory, in a real window.
#[test]
#[ignore = "opens a window for a moment"]
fn pictures_are_drawn_in_a_window() {
    use winit::application::ApplicationHandler;
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, EventLoop};
    use winit::platform::windows::EventLoopBuilderExtWindows;
    struct Test(Vec<Vec<u8>>);
    impl ApplicationHandler for Test {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            let attributes = Window::default_attributes().with_visible(false);
            let window = Arc::new(event_loop.create_window(attributes).unwrap());
            // Windows gives no swap chain outside the signed-in session
            // (over ssh, say): only the drawing from memory is tested.
            let gpu = on_gpu(&window).map(|_| ());
            println!("on the GPU: {gpu:?}");
            let mut s = Screen::new(&window, SIZE, Arc::new(|| {})).unwrap();
            assert_eq!(matches!(s.output, Output::Gpu(_)), gpu.is_ok());
            for (n, f) in self.0.iter().enumerate() {
                if n == 20 {
                    s.resized(PhysicalSize::new(500, 300));
                }
                assert_eq!(s.show(n == 0, f).unwrap(), Shown::Yes);
                s.try_draw().unwrap();
            }
            assert_eq!(matches!(s.output, Output::Gpu(_)), gpu.is_ok());
            assert!(s.last.is_some());
            // (A window takes one kind of drawing or the other.)
            drop(s);
            let window = Window::default_attributes().with_visible(false);
            let window = Arc::new(event_loop.create_window(window).unwrap());
            let (mut decoder, output) = in_memory(&window).unwrap();
            let last = self
                .0
                .iter()
                .filter_map(|f| decoder.decode(f).unwrap())
                .last();
            let mut s = Screen {
                handle: window,
                decoder,
                output,
                window: (400, 300),
                last,
                silent: 0,
            };
            assert!(s.last.is_some());
            s.try_draw().unwrap();
            event_loop.exit();
        }
        fn window_event(
            &mut self,
            _: &ActiveEventLoop,
            _: winit::window::WindowId,
            _: WindowEvent,
        ) {
        }
    }
    let mut test = Test(frames());
    EventLoop::builder()
        .with_any_thread(true)
        .build()
        .unwrap()
        .run_app(&mut test)
        .unwrap();
}
