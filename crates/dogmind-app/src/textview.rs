//! The transcript as a windowless RichEdit, drawn through Direct2D and DirectWrite on the CPU: so its emoji are in colour, as in the rest of
//! the window. A window of its own class holds the text services and hands them every message it is sent, as a RichEdit window does with its
//! own: what the app sends it, and its subclass, stay as they were.
//!
//! The host's side of it (`ITextHost2`) is written out here by hand. The windows crate has the interface, but with no IID: the text services ask
//! for it by its own, and a host that does not answer to that is drawn with GDI.

use std::cell::Cell;
use std::ffi::c_void;

use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory1, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BeginPaint, BitBlt, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, EndPaint, GetDC, GetObjectType, GetSysColor, OBJ_BITMAP, InvalidateRect, ReleaseDC, ScreenToClient, SelectObject, UpdateWindow, COLOR_WINDOW, HBITMAP, HDC, HRGN, PAINTSTRUCT, SRCCOPY};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Controls::{EnableScrollBar, SetScrollInfo, SetScrollPos, ShowScrollBar};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;

const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IID_ITEXTHOST: GUID = GUID::from_u128(0x13e670f4_1a5a_11cf_abeb_00aa00b65ea1);
const IID_ITEXTHOST2: GUID = GUID::from_u128(0x13e670f5_1a5a_11cf_abeb_00aa00b65ea1);
const IID_ITEXTSERVICES2: GUID = GUID::from_u128(0x8d33f741_cf58_11ce_a89d_00aa006cadc5);

// TXTBIT_
const RICHTEXT: u32 = 0x1;
const MULTILINE: u32 = 0x2;
const READONLY: u32 = 0x4;
const HIDESELECTION: u32 = 0x20;
const SAVESELECTION: u32 = 0x40;
const WORDWRAP: u32 = 0x400;
const DISABLEDRAG: u32 = 0x1000;
const BACKSTYLECHANGE: u32 = 0x4000;
const SCROLLBARCHANGE: u32 = 0x10000;
const CLIENTRECTCHANGE: u32 = 0x100000;
/// The bits that only say something changed, from VIEWINSETCHANGE to CLIENTRECTCHANGE: set when they are sent.
const CHANGES: u32 = 0x1F_E000;
const D2DDWRITE: u32 = 0x100_0000;
const PROPERTIES: u32 = RICHTEXT | MULTILINE | READONLY | HIDESELECTION | SAVESELECTION | WORDWRAP | DISABLEDRAG | D2DDWRITE;

// The edit styles RichEdit reads, some of them on the bits of others.
const ES_MULTILINE: u32 = 0x4;
const ES_NOOLEDRAGDROP: u32 = 0x8;
const ES_AUTOVSCROLL: u32 = 0x40;
const ES_AUTOHSCROLL: u32 = 0x80;
const ES_NOHIDESEL: u32 = 0x100;
const ES_READONLY: u32 = 0x800;
const ES_DISABLENOSCROLL: u32 = 0x2000;
const ES_SAVESEL: u32 = 0x8000;

const EM_GETRECT: u32 = 0xB2;
const EM_SETRECT: u32 = 0xB3;
const EM_SETRECTNP: u32 = 0xB4;
const EM_SETREADONLY: u32 = 0xCF;
const EM_SETTEXTMODE: u32 = WM_USER + 89;
const TM_PLAINTEXT: usize = 1;
const EM_SETBKGNDCOLOR: u32 = WM_USER + 67;

pub const CLASS: &str = "DogText";

/// `ITextHost2`'s table, in the order of TextServ.h.
#[repr(C)]
struct HostTable {
    query_interface: unsafe extern "system" fn(*mut Host, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut Host) -> u32,
    release: unsafe extern "system" fn(*mut Host) -> u32,
    get_dc: unsafe extern "system" fn(*mut Host) -> HDC,
    release_dc: unsafe extern "system" fn(*mut Host, HDC) -> i32,
    show_scroll_bar: unsafe extern "system" fn(*mut Host, i32, i32) -> i32,
    enable_scroll_bar: unsafe extern "system" fn(*mut Host, i32, i32) -> i32,
    set_scroll_range: unsafe extern "system" fn(*mut Host, i32, i32, i32, i32) -> i32,
    set_scroll_pos: unsafe extern "system" fn(*mut Host, i32, i32, i32) -> i32,
    invalidate_rect: unsafe extern "system" fn(*mut Host, *const RECT, i32),
    view_change: unsafe extern "system" fn(*mut Host, i32),
    create_caret: unsafe extern "system" fn(*mut Host, HBITMAP, i32, i32) -> i32,
    show_caret: unsafe extern "system" fn(*mut Host, i32) -> i32,
    set_caret_pos: unsafe extern "system" fn(*mut Host, i32, i32) -> i32,
    set_timer: unsafe extern "system" fn(*mut Host, u32, u32) -> i32,
    kill_timer: unsafe extern "system" fn(*mut Host, u32),
    scroll_window_ex: unsafe extern "system" fn(*mut Host, i32, i32, *const RECT, *const RECT, HRGN, *mut RECT, u32),
    set_capture: unsafe extern "system" fn(*mut Host, i32),
    set_focus: unsafe extern "system" fn(*mut Host),
    set_cursor: unsafe extern "system" fn(*mut Host, HCURSOR, i32),
    screen_to_client: unsafe extern "system" fn(*mut Host, *mut POINT) -> i32,
    client_to_screen: unsafe extern "system" fn(*mut Host, *mut POINT) -> i32,
    activate: unsafe extern "system" fn(*mut Host, *mut i32) -> i32,
    deactivate: unsafe extern "system" fn(*mut Host, i32) -> i32,
    get_client_rect: unsafe extern "system" fn(*mut Host, *mut RECT) -> i32,
    get_view_inset: unsafe extern "system" fn(*mut Host, *mut RECT) -> i32,
    get_char_format: unsafe extern "system" fn(*mut Host, *mut *const c_void) -> i32,
    get_para_format: unsafe extern "system" fn(*mut Host, *mut *const c_void) -> i32,
    get_sys_color: unsafe extern "system" fn(*mut Host, i32) -> u32,
    get_back_style: unsafe extern "system" fn(*mut Host, *mut i32) -> i32,
    get_max_length: unsafe extern "system" fn(*mut Host, *mut u32) -> i32,
    get_scroll_bars: unsafe extern "system" fn(*mut Host, *mut u32) -> i32,
    get_password_char: unsafe extern "system" fn(*mut Host, *mut u16) -> i32,
    get_accelerator_pos: unsafe extern "system" fn(*mut Host, *mut i32) -> i32,
    get_extent: unsafe extern "system" fn(*mut Host, *mut SIZE) -> i32,
    on_char_format_change: unsafe extern "system" fn(*mut Host, *const c_void) -> i32,
    on_para_format_change: unsafe extern "system" fn(*mut Host, *const c_void) -> i32,
    get_property_bits: unsafe extern "system" fn(*mut Host, u32, *mut u32) -> i32,
    notify: unsafe extern "system" fn(*mut Host, u32, *mut c_void) -> i32,
    imm_get_context: unsafe extern "system" fn(*mut Host) -> *mut c_void,
    imm_release_context: unsafe extern "system" fn(*mut Host, *mut c_void),
    get_selection_bar_width: unsafe extern "system" fn(*mut Host, *mut i32) -> i32,
    // ITextHost2
    is_double_click_pending: unsafe extern "system" fn(*mut Host) -> i32,
    get_window: unsafe extern "system" fn(*mut Host, *mut HWND) -> i32,
    set_foreground_window: unsafe extern "system" fn(*mut Host) -> i32,
    get_palette: unsafe extern "system" fn(*mut Host) -> *mut c_void,
    get_east_asian_flags: unsafe extern "system" fn(*mut Host, *mut i32) -> i32,
    set_cursor2: unsafe extern "system" fn(*mut Host, HCURSOR, i32) -> HCURSOR,
    free_text_services_notification: unsafe extern "system" fn(*mut Host),
    get_edit_style: unsafe extern "system" fn(*mut Host, u32, *mut u32) -> i32,
    get_window_styles: unsafe extern "system" fn(*mut Host, *mut u32, *mut u32) -> i32,
    show_drop_caret: unsafe extern "system" fn(*mut Host, i32, HDC, *const RECT) -> i32,
    destroy_caret: unsafe extern "system" fn(*mut Host) -> i32,
    get_horz_extent: unsafe extern "system" fn(*mut Host, *mut i32) -> i32,
}

/// The formats the text starts in, before the app sets its own: what the text services ask the host for, and tell it of when they change.
/// Sized for CHARFORMAT2W and PARAFORMAT2, whichever they give.
#[repr(C, align(4))]
struct Format<const N: usize>([u8; N]);

/// The host: what the text services are told of the window, and the window's way to them.
#[repr(C)]
struct Host {
    table: *const HostTable,
    refs: Cell<u32>,
    window: HWND,
    services: Cell<*mut c_void>,
    /// The text's ITextDocument, once asked for: emoji are set in their face through it.
    document: Cell<*mut c_void>,
    /// While emoji are given their face: TOM writes nothing to a read-only text, its formats included.
    unlocked: Cell<bool>,
    /// A plain text, by EM_SETTEXTMODE: what is pasted into it is its words, and no table or face of where they were.
    plain: Cell<bool>,
    /// The rectangle the text services last laid the text out in.
    laid_out: Cell<Option<RECT>>,
    /// What the fades are drawn with, and the page's colour they are of. Of the target, and goes with it.
    fade_stops: std::cell::RefCell<Option<(u32, windows::Win32::Graphics::Direct2D::ID2D1GradientStopCollection)>>,
    /// The window's element in UI Automation, once it is asked for: what a screen reader reads (`access`).
    access: std::cell::RefCell<Option<windows::Win32::UI::Accessibility::IRawElementProviderSimple>>,
    /// What that element is called, in English (`lang::t` says it in the person's language): the window's own name would be all of its text.
    name: Cell<&'static str>,
    /// What the services asked to have drawn again while the window drew nothing (WM_SETREDRAW off): asked again when it draws once more.
    /// An invisible window keeps no such request, and a line that changed meanwhile would stay as it was, in part.
    missed: Cell<Option<RECT>>,
    /// The text's rectangle, as EM_SETRECT gave it: the window's client area where none was given.
    view: Cell<Option<RECT>>,
    /// The page's colour, around the text's rectangle as within it.
    background: Cell<u32>,
    char_format: std::cell::UnsafeCell<Format<116>>,
    para_format: std::cell::UnsafeCell<Format<188>>,
    target: std::cell::RefCell<Option<(ID2D1Factory1, ID2D1DCRenderTarget)>>,
    /// How far, in device-independent pixels, the text fades into the page at an edge it goes on past: a line the edge cuts in half
    /// read as letters gone wrong. None for 0.
    fade: Cell<i32>,
    /// Whether text went on above and below the view when the fades were last drawn.
    faded: Cell<(bool, bool)>,
}

static TABLE: HostTable = HostTable {
    query_interface,
    add_ref,
    release,
    get_dc,
    release_dc,
    show_scroll_bar,
    enable_scroll_bar,
    set_scroll_range,
    set_scroll_pos,
    invalidate_rect,
    view_change,
    create_caret,
    show_caret,
    set_caret_pos,
    set_timer,
    kill_timer,
    scroll_window_ex,
    set_capture,
    set_focus,
    set_cursor,
    screen_to_client,
    client_to_screen,
    activate,
    deactivate,
    get_client_rect,
    get_view_inset,
    get_char_format,
    get_para_format,
    get_sys_color,
    get_back_style,
    get_max_length,
    get_scroll_bars,
    get_password_char,
    get_accelerator_pos,
    get_extent,
    on_char_format_change,
    on_para_format_change,
    get_property_bits,
    notify,
    imm_get_context,
    imm_release_context,
    get_selection_bar_width,
    is_double_click_pending,
    get_window,
    set_foreground_window,
    get_palette,
    get_east_asian_flags,
    set_cursor2,
    free_text_services_notification,
    get_edit_style,
    get_window_styles,
    show_drop_caret,
    destroy_caret,
    get_horz_extent,
};

/// A slot of the text services' table: `ITextServices2`, in the order of TextServ.h.
mod slot {
    pub const RELEASE: usize = 2;
    pub const SEND_MESSAGE: usize = 3;
    pub const DRAW: usize = 4;
    pub const GET_VSCROLL: usize = 6;
    pub const SET_CURSOR: usize = 7;
    pub const IN_PLACE_ACTIVATE: usize = 9;
    pub const IN_PLACE_DEACTIVATE: usize = 10;
    pub const UI_ACTIVATE: usize = 11;
    pub const UI_DEACTIVATE: usize = 12;
    pub const PROPERTY_BITS_CHANGE: usize = 19;
    pub const DRAW_D2D: usize = 22;
}

impl Host {
    fn new(window: HWND) -> Host {
        let mut char_format = Format([0u8; 116]);
        let mut para_format = Format([0u8; 188]);
        // CHARFORMAT2W: size, mask, effects, height in twips, offset, colour, charset, pitch, face. Segoe UI at 11 points, in the window's colour.
        let put = |bytes: &mut [u8], at: usize, value: &[u8]| bytes[at..at + value.len()].copy_from_slice(value);
        put(&mut char_format.0, 0, &116u32.to_le_bytes());
        put(&mut char_format.0, 4, &0xF800_003Fu32.to_le_bytes()); // CFM_ALL
        put(&mut char_format.0, 8, &0x4000_0000u32.to_le_bytes()); // CFE_AUTOCOLOR
        put(&mut char_format.0, 12, &220i32.to_le_bytes());
        char_format.0[24] = 1; // DEFAULT_CHARSET
        for (index, unit) in "Segoe UI".encode_utf16().enumerate() {
            put(&mut char_format.0, 26 + 2 * index, &unit.to_le_bytes());
        }
        // PARAFORMAT: size, mask (PFM_ALL), numbering, effects, indents, offset, alignment (left), one tab of half an inch.
        put(&mut para_format.0, 0, &156u32.to_le_bytes());
        put(&mut para_format.0, 4, &0x8001_003Fu32.to_le_bytes());
        put(&mut para_format.0, 24, &1u16.to_le_bytes());
        put(&mut para_format.0, 26, &1i16.to_le_bytes());
        put(&mut para_format.0, 28, &720i32.to_le_bytes());
        Host {
            table: &TABLE,
            refs: Cell::new(1),
            window,
            services: Cell::new(std::ptr::null_mut()),
            document: Cell::new(std::ptr::null_mut()),
            unlocked: Cell::new(false),
            plain: Cell::new(false),
            laid_out: Cell::new(None),
            fade_stops: std::cell::RefCell::new(None),
            access: std::cell::RefCell::new(None),
            name: Cell::new("Conversation"),
            missed: Cell::new(None),
            view: Cell::new(None),
            background: Cell::new(unsafe { GetSysColor(COLOR_WINDOW) }),
            char_format: std::cell::UnsafeCell::new(char_format),
            para_format: std::cell::UnsafeCell::new(para_format),
            target: std::cell::RefCell::new(None),
            fade: Cell::new(0),
            faded: Cell::new((false, false)),
        }
    }

    /// Whether there is text above the view, and below it.
    unsafe fn goes_on(&self) -> (bool, bool) {
        if self.services.get().is_null() {
            return (false, false);
        }
        let call: unsafe extern "system" fn(*mut c_void, *mut i32, *mut i32, *mut i32, *mut i32, *mut i32) -> i32 = self.slot(slot::GET_VSCROLL);
        let (mut least, mut most, mut at, mut page, mut on) = (0, 0, 0, 0, 0);
        if call(self.services.get(), &mut least, &mut most, &mut at, &mut page, &mut on) < 0 {
            return (false, false);
        }
        (at > least, at + page < most)
    }

    /// The bands at the top and the bottom of the text where it fades, in the window's pixels: none when it does not.
    fn fade_bands(&self) -> Option<(RECT, RECT)> {
        let length = self.fade.get();
        if length <= 0 {
            return None;
        }
        let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(self.window) }.max(96) as i32;
        let (client, text) = (self.client(), self.text_rect());
        let band = (length * dpi / 96).min((text.bottom - text.top) / 4).max(0);
        Some((RECT { left: client.left, top: text.top, right: client.right, bottom: text.top + band }, RECT { left: client.left, top: text.bottom - band, right: client.right, bottom: text.bottom }))
    }

    /// The bands asked to be drawn again, as far in as `reach` more: what was in a band is somewhere else after a scroll, faded still.
    unsafe fn bands_again(&self, reach: i32) {
        if let Some((top, bottom)) = self.fade_bands() {
            // (a window that draws nothing keeps no such request: what it missed is drawn when it draws again)
            let drawn = IsWindowVisible(self.window) != 0;
            for band in [RECT { bottom: top.bottom + reach, ..top }, RECT { top: bottom.top - reach, ..bottom }] {
                InvalidateRect(self.window, &band, 0);
                if drawn {
                    dirty(self.window, band);
                }
            }
        }
    }

    /// The page's colour over the text, from none to all of it, at each edge the text goes on past, in whatever of the two bands is being drawn.
    unsafe fn draw_fades(&self, pieces: &[Piece]) {
        let Some((top, bottom)) = self.fade_bands() else { return };
        let (above, below) = self.goes_on();
        self.faded.set((above, below));
        // (each from where the text is whole to the edge that cuts it)
        for (wanted, band, from, to) in [(above, top, top.bottom, top.top), (below, bottom, bottom.top, bottom.bottom)] {
            for piece in pieces.iter().filter(|piece| wanted && !piece.bitmap.is_null()) {
                let area = RECT { left: band.left.max(piece.area.left), top: band.top.max(piece.area.top), right: band.right.min(piece.area.right), bottom: band.bottom.min(piece.area.bottom) };
                if area.left < area.right && area.top < area.bottom {
                    self.draw_fade(piece, area, from, to);
                }
            }
        }
    }

    /// A fade in `area` of the window: the text whole at the row `from`, and gone at the row `to`.
    unsafe fn draw_fade(&self, piece: &Piece, area: RECT, from: i32, to: i32) {
        use windows::Win32::Graphics::Direct2D::Common::{D2D1_GRADIENT_STOP, D2D_RECT_F};
        use windows::Win32::Graphics::Direct2D::{D2D1_EXTEND_MODE_CLAMP, D2D1_GAMMA_2_2, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES};
        let Some(target) = self.target() else { return };
        let Some(dip) = self.begin(&target, piece, area) else { return };
        let page = self.background.get();
        let colour = |alpha: f32| D2D1_COLOR_F { r: (page & 0xFF) as f32 / 255.0, g: ((page >> 8) & 0xFF) as f32 / 255.0, b: ((page >> 16) & 0xFF) as f32 / 255.0, a: alpha };
        // (made once for a page's colour: making them took longer than drawing with them)
        let mut kept = self.fade_stops.borrow_mut();
        if kept.as_ref().is_none_or(|(of, _)| *of != page) {
            let stops = [D2D1_GRADIENT_STOP { position: 0.0, color: colour(0.0) }, D2D1_GRADIENT_STOP { position: 1.0, color: colour(1.0) }];
            *kept = target.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok().map(|stops| (page, stops));
        }
        let line = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: windows_numerics::Vector2 { X: 0.0, Y: from as f32 * dip }, endPoint: windows_numerics::Vector2 { X: 0.0, Y: to as f32 * dip } };
        let brush = kept.as_ref().and_then(|(_, stops)| target.CreateLinearGradientBrush(&line, None, stops).ok());
        drop(kept);
        if let Some(brush) = brush {
            let area = D2D_RECT_F { left: area.left as f32 * dip, top: area.top as f32 * dip, right: area.right as f32 * dip, bottom: area.bottom as f32 * dip };
            target.FillRectangle(&area, &brush);
        }
        self.end(&target);
    }

    unsafe fn slot<F: Copy>(&self, index: usize) -> F {
        let table = *(self.services.get() as *const *const usize);
        std::mem::transmute_copy(&*table.add(index))
    }

    /// A message to the text services: what they say of it, and its result.
    unsafe fn send(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> (i32, LRESULT) {
        let call: unsafe extern "system" fn(*mut c_void, u32, WPARAM, LPARAM, *mut LRESULT) -> i32 = self.slot(slot::SEND_MESSAGE);
        let mut result = 0;
        let said = call(self.services.get(), message, wparam, lparam, &mut result);
        (said, result)
    }

    unsafe fn call0(&self, index: usize) -> i32 {
        let call: unsafe extern "system" fn(*mut c_void) -> i32 = self.slot(index);
        call(self.services.get())
    }

    /// The text's rectangle has changed: the services are told, and activated in place again over it, which is what they lay out from.
    ///
    /// Activated, they lay out all of the text anew, whatever has changed and if nothing has: 140 ms for a conversation of 150,000 characters, twice for each line the composer gained or
    /// lost. A new height moves no line: it reaches them with the next drawing, which is given the rectangle, and one pixel is drawn for that (0.7 ms).
    unsafe fn rect_changed(&self) {
        let rect = self.text_rect();
        let as_wide = |was: &RECT| (was.left, was.top, was.right) == (rect.left, rect.top, rect.right) && was.bottom > was.top && rect.bottom > rect.top;
        if let Some(was) = self.laid_out.get().filter(as_wide) {
            if was.bottom == rect.bottom {
                return;
            }
            self.bits_changed(CLIENTRECTCHANGE);
            let device = GetDC(self.window);
            let drawn = self.text_of(device, RECT { right: rect.left + 1, bottom: rect.top + 1, ..rect }).is_some();
            ReleaseDC(self.window, device);
            if drawn {
                self.laid_out.set(Some(rect));
                self.page_changed();
                return;
            }
        }
        self.lay_out();
    }

    /// The bar's page as tall as the view is now. The services tell the host of a range only when the range changes, and a new height alone changes none: a bar left with the page of a
    /// taller view ends before the text does, and the wheel, which goes as far as the bar says, could not reach the last lines. Also clamps the vertical scroll offset when the view grows
    /// taller so a pasted multi-line draft is never left stranded with only its last line at the top above empty space.
    unsafe fn page_changed(&self) {
        if self.style() & WS_VSCROLL == 0 {
            return;
        }
        let call: unsafe extern "system" fn(*mut c_void, *mut i32, *mut i32, *mut i32, *mut i32, *mut i32) -> i32 = self.slot(slot::GET_VSCROLL);
        let (mut least, mut most, mut pos, mut page, mut on) = (0, 0, 0, 0, 0);
        if call(self.services.get(), &mut least, &mut most, &mut pos, &mut page, &mut on) < 0 {
            return;
        }
        let max_pos = if on == 0 { 0 } else { (most - page).max(least) };
        let mut current = POINT { x: 0, y: 0 };
        let _ = self.send(WM_USER + 221, 0, std::ptr::addr_of_mut!(current) as isize); // EM_GETSCROLLPOS
        if pos > max_pos || current.y > max_pos {
            let mut target = POINT { x: current.x, y: max_pos };
            let _ = self.send(WM_USER + 222, 0, std::ptr::addr_of_mut!(target) as isize); // EM_SETSCROLLPOS
            let _ = call(self.services.get(), &mut least, &mut most, &mut pos, &mut page, &mut on);
            InvalidateRect(self.window, std::ptr::null(), 0);
        }
        // (with all of the text in view the bar is off, and its range is left from when there was more: a page given to it would turn it on)
        if on == 0 {
            return;
        }
        let mut info: SCROLLINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SCROLLINFO>() as u32;
        info.fMask = SIF_PAGE | SIF_POS | if self.style() & ES_DISABLENOSCROLL != 0 { SIF_DISABLENOSCROLL } else { 0 };
        info.nPage = page.max(0) as u32;
        info.nPos = pos;
        SetScrollInfo(self.window, SB_VERT as _, &info, 1);
    }

    /// All of the text laid out anew in its rectangle.
    unsafe fn lay_out(&self) {
        self.bits_changed(CLIENTRECTCHANGE);
        let activate: unsafe extern "system" fn(*mut c_void, *const RECT) -> i32 = self.slot(slot::IN_PLACE_ACTIVATE);
        let rect = self.text_rect();
        activate(self.services.get(), &rect);
        self.laid_out.set(Some(rect));
        self.page_changed();
    }

    /// A part to be drawn again once the window draws: added to what is missed already.
    fn missing(&self, area: RECT) {
        let all = match self.missed.get() {
            Some(was) => RECT { left: was.left.min(area.left), top: was.top.min(area.top), right: was.right.max(area.right), bottom: was.bottom.max(area.bottom) },
            None => area,
        };
        self.missed.set(Some(all));
    }

    unsafe fn bits_changed(&self, mask: u32) {
        let call: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 = self.slot(slot::PROPERTY_BITS_CHANGE);
        call(self.services.get(), mask, self.property_bits() & mask | (mask & CHANGES));
    }

    fn style(&self) -> u32 {
        unsafe { GetWindowLongPtrW(self.window, GWL_STYLE) as u32 }
    }

    fn property_bits(&self) -> u32 {
        let style = self.style();
        // (said again with every change of the others: a plain text told it is rich becomes rich)
        let mut bits = D2DDWRITE | if self.plain.get() { 0 } else { RICHTEXT };
        if style & ES_MULTILINE != 0 {
            bits |= MULTILINE;
            if style & (WS_HSCROLL | ES_AUTOHSCROLL) == 0 {
                bits |= WORDWRAP;
            }
        }
        if style & ES_READONLY != 0 && !self.unlocked.get() {
            bits |= READONLY;
        }
        if style & ES_NOHIDESEL == 0 {
            bits |= HIDESELECTION;
        }
        if style & ES_SAVESEL != 0 {
            bits |= SAVESELECTION;
        }
        if style & ES_NOOLEDRAGDROP != 0 {
            bits |= DISABLEDRAG;
        }
        bits
    }

    fn client(&self) -> RECT {
        let mut client = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        unsafe { GetClientRect(self.window, &mut client) };
        client
    }

    /// Where the text is laid out: the rectangle EM_SETRECT gave, or all of the window.
    fn text_rect(&self) -> RECT {
        self.view.get().unwrap_or_else(|| self.client())
    }

    /// The text services for this host, made in the D2D mode it asks for. False where Msftedit has none to give.
    unsafe fn start(&self) -> bool {
        type Create = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32;
        // (loaded once, for as long as the app runs: what it makes lives in it. Once per window, each one's load was never given back.)
        static LIBRARY: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let library = *LIBRARY.get_or_init(|| {
            // (before the first text services: they keep the collection they are first given)
            lent::the_shipped_face();
            LoadLibraryW(crate::paint::wide("Msftedit.dll").as_ptr()) as usize
        }) as *mut c_void;
        if library.is_null() {
            return false;
        }
        let Some(create) = GetProcAddress(library, c"CreateTextServices".as_ptr().cast()) else { return false };
        let create: Create = std::mem::transmute(create);
        let mut unknown: *mut c_void = std::ptr::null_mut();
        if create(std::ptr::null_mut(), self as *const Host as *mut c_void, &mut unknown) < 0 || unknown.is_null() {
            return false;
        }
        let table = *(unknown as *const *const usize);
        let query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 = std::mem::transmute(*table);
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*table.add(slot::RELEASE));
        let mut services: *mut c_void = std::ptr::null_mut();
        let found = query(unknown, &IID_ITEXTSERVICES2, &mut services);
        release(unknown);
        if found < 0 || services.is_null() {
            return false;
        }
        self.services.set(services);
        let activate: unsafe extern "system" fn(*mut c_void, *const RECT) -> i32 = self.slot(slot::IN_PLACE_ACTIVATE);
        let rect = self.text_rect();
        activate(services, &rect);
        self.laid_out.set(Some(rect));
        true
    }

    unsafe fn stop(&self) {
        let document = self.document.replace(std::ptr::null_mut());
        if !document.is_null() {
            let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*(*(document as *const *const usize)).add(slot::RELEASE));
            release(document);
        }
        let services = self.services.replace(std::ptr::null_mut());
        if services.is_null() {
            return;
        }
        let table = *(services as *const *const usize);
        let deactivate: unsafe extern "system" fn(*mut c_void) -> i32 = std::mem::transmute(*table.add(slot::IN_PLACE_DEACTIVATE));
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*table.add(slot::RELEASE));
        deactivate(services);
        release(services);
    }

    unsafe fn target(&self) -> Option<ID2D1DCRenderTarget> {
        let mut slot = self.target.borrow_mut();
        if slot.is_none() {
            // (the newest there is: a target from it draws colour glyphs, where the text services ask it to)
            let factory: ID2D1Factory1 = match D2D1CreateFactory::<windows::Win32::Graphics::Direct2D::ID2D1Factory7>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) {
                Ok(newest) => newest.cast().ok()?,
                Err(_) => D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?,
            };
            let properties = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let target = factory.CreateDCRenderTarget(&properties).ok()?;
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
            *slot = Some((factory, target));
        }
        slot.as_ref().map(|(_, target)| target.clone())
    }

    /// The window's pixels in each of `parts`, on `device`: the page, the text over it, and what lies over the text. With GDI where Direct2D cannot.
    ///
    /// Each part is made whole in a bitmap of its own, and the bitmaps are put on the window at the end, one right after the other: a frame that is taken of the window while it is being
    /// drawn has an area as it was or as it is, and no icon or rounded corner is ever off for the few milliseconds between the text's being drawn and its own.
    unsafe fn draw(&self, device: HDC, parts: &[RECT], on_window: bool) {
        let mut pieces = self.pieces_of(device, parts);
        // (before the fades: a card is found by its colour, which is not its own in them)
        let more = crate::ui::round_cards(self.window, &pieces);
        if on_window && !more.is_empty() {
            let others = self.pieces_of(device, &more);
            crate::ui::round_cards(self.window, &others);
            pieces.extend(others);
        } else {
            // (a picture of the window: the window is still to have them)
            for corner in &more {
                InvalidateRect(self.window, corner, 0);
            }
        }
        // (under the fades, as the text is: the rows of a card the view's edge cuts stood out whole of the card faded around them)
        for piece in &pieces {
            crate::ui::paint_overlays(self.window, piece.device, -piece.left, -piece.top);
        }
        self.draw_fades(&pieces);
        for piece in &pieces {
            if !piece.bitmap.is_null() {
                let area = piece.area;
                BitBlt(device, area.left, area.top, area.right - area.left, area.bottom - area.top, piece.device, 0, 0, SRCCOPY);
            }
        }
    }

    /// Each of `parts` with the page and the text in it.
    unsafe fn pieces_of(&self, device: HDC, parts: &[RECT]) -> Vec<Piece> {
        let client = self.client();
        let mut pieces: Vec<Piece> = Vec::with_capacity(parts.len());
        for part in parts {
            let part = RECT { left: part.left.max(client.left), top: part.top.max(client.top), right: part.right.min(client.right), bottom: part.bottom.min(client.bottom) };
            if part.right <= part.left || part.bottom <= part.top {
                continue;
            }
            if crate::ui::test_log_on() {
                crate::ui::test_log(&format!("paint {},{},{},{}", part.left, part.top, part.right, part.bottom));
            }
            pieces.push(self.text_of(device, part).unwrap_or_else(|| {
                self.text_with_gdi(device);
                Piece::drawn_on(device, part)
            }));
        }
        pieces
    }

    /// The page and the text in `area`, in a bitmap of it. None where Direct2D cannot.
    ///
    /// The target is bound over `area` only, and moved by as much: so a line that comes in costs that line, not the window. It is at the
    /// window's DPI, as the text services take theirs from it: their pixels are then the window's, and so are the places they give.
    unsafe fn text_of(&self, device: HDC, area: RECT) -> Option<Piece> {
        let target = self.target()?;
        let text = self.text_rect();
        let bounds = windows::Win32::Foundation::RECTL { left: text.left, top: text.top, right: text.right, bottom: text.bottom };
        let mut update = area;
        let (width, height) = (area.right - area.left, area.bottom - area.top);
        let memory = CreateCompatibleDC(device);
        let bitmap = CreateCompatibleBitmap(device, width, height);
        let piece = Piece { device: memory, bitmap, previous: SelectObject(memory, bitmap), left: area.left, top: area.top, area };
        let dip = self.begin(&target, &piece, area)?;
        let page = self.background.get();
        target.Clear(Some(&D2D1_COLOR_F { r: (page & 0xFF) as f32 / 255.0, g: ((page >> 8) & 0xFF) as f32 / 255.0, b: ((page >> 16) & 0xFF) as f32 / 255.0, a: 1.0 }));
        target.SetTransform(&windows_numerics::Matrix3x2::translation(-area.left as f32 * dip, -area.top as f32 * dip));
        let call: unsafe extern "system" fn(*mut c_void, *mut c_void, *const windows::Win32::Foundation::RECTL, *mut RECT, i32) -> i32 = self.slot(slot::DRAW_D2D);
        let plain = color::on(target.as_raw());
        let drawn = call(self.services.get(), target.as_raw(), &bounds, &mut update, 0);
        color::off(target.as_raw(), plain);
        (self.end(&target) && drawn >= 0).then_some(piece)
    }

    /// The target over `area` of the window, which is in `piece`, drawing in the window's own places. Gives how much of a DIP a pixel is.
    unsafe fn begin(&self, target: &ID2D1DCRenderTarget, piece: &Piece, area: RECT) -> Option<f32> {
        let within = windows::Win32::Foundation::RECT { left: area.left - piece.left, top: area.top - piece.top, right: area.right - piece.left, bottom: area.bottom - piece.top };
        target.BindDC(windows::Win32::Graphics::Gdi::HDC(piece.device), &within).ok()?;
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(self.window).max(96) as f32;
        target.SetDpi(dpi, dpi);
        target.BeginDraw();
        let dip = 96.0 / dpi;
        target.SetTransform(&windows_numerics::Matrix3x2::translation(-area.left as f32 * dip, -area.top as f32 * dip));
        Some(dip)
    }

    unsafe fn end(&self, target: &ID2D1DCRenderTarget) -> bool {
        let ended = target.EndDraw(None, None);
        if ended.is_err() {
            *self.target.borrow_mut() = None;
            *self.fade_stops.borrow_mut() = None;
        }
        ended.is_ok()
    }

    /// TxDraw, on the device: DVASPECT_CONTENT, TXTVIEW_ACTIVE.
    unsafe fn text_with_gdi(&self, device: HDC) {
        type Draw = unsafe extern "system" fn(*mut c_void, u32, i32, *mut c_void, *mut c_void, HDC, HDC, *const windows::Win32::Foundation::RECTL, *const c_void, *mut RECT, isize, u32, i32) -> i32;
        let text = self.text_rect();
        let bounds = windows::Win32::Foundation::RECTL { left: text.left, top: text.top, right: text.right, bottom: text.bottom };
        let mut update = self.client();
        let call: Draw = self.slot(slot::DRAW);
        call(self.services.get(), 1, 0, std::ptr::null_mut(), std::ptr::null_mut(), device, std::ptr::null_mut(), &bounds, std::ptr::null(), &mut update, 0, 0, 0);
    }
}

/// A part of the window as it is made, before it is put there: `area` of the window, on `device`, whose first pixel is the window's `left`, `top`.
pub struct Piece {
    pub device: HDC,
    pub left: i32,
    pub top: i32,
    pub area: RECT,
    /// Its own, with the device: null where it is drawn on the window itself.
    bitmap: HBITMAP,
    previous: windows_sys::Win32::Graphics::Gdi::HGDIOBJ,
}

impl Piece {
    /// What has been drawn on a device already, its places the window's.
    pub fn drawn_on(device: HDC, area: RECT) -> Piece {
        Piece { device, left: 0, top: 0, area, bitmap: std::ptr::null_mut(), previous: std::ptr::null_mut() }
    }
}

impl Drop for Piece {
    fn drop(&mut self) {
        if !self.bitmap.is_null() {
            unsafe {
                SelectObject(self.device, self.previous);
                DeleteObject(self.bitmap);
                DeleteDC(self.device);
            }
        }
    }
}

/// More parts than this are drawn as the one rectangle around them.
const MOST_PARTS: usize = 16;

/// What of an update is drawn: each of its rectangles on its own, or the one around them all where they are many or leave little of it out. A
/// frame that follows an answer as it comes asks for the strip the text left at the foot and for the fades at the top and at the foot, and the one
/// rectangle around those is all of the window: drawn whole each frame, a maximized window spent most of its time on it.
fn parts_to_draw(rects: &[RECT], around: RECT) -> Vec<RECT> {
    let sum: i64 = rects.iter().map(area_of).sum();
    if rects.len() < 2 || rects.len() > MOST_PARTS || sum * 4 >= area_of(&around) * 3 {
        return vec![around];
    }
    rects.to_vec()
}

fn area_of(rect: &RECT) -> i64 {
    i64::from((rect.right - rect.left).max(0)) * i64::from((rect.bottom - rect.top).max(0))
}

/// The rectangles of a region, as GDI keeps them: in bands from the top, left to right within each.
unsafe fn region_rects(region: HRGN) -> Vec<RECT> {
    use windows_sys::Win32::Graphics::Gdi::{GetRegionData, RGNDATAHEADER};
    let size = GetRegionData(region, 0, std::ptr::null_mut());
    if size == 0 {
        return Vec::new();
    }
    let mut data = vec![0u32; (size as usize).div_ceil(4)];
    if GetRegionData(region, size, data.as_mut_ptr().cast()) == 0 {
        return Vec::new();
    }
    let header = &*(data.as_ptr() as *const RGNDATAHEADER);
    let first = (data.as_ptr() as *const u8).add(header.dwSize as usize) as *const RECT;
    std::slice::from_raw_parts(first, header.nCount as usize).to_vec()
}

impl Host {
    /// `region` of the window drawn on `device`, in the parts `parts_to_draw` gives. `around` is the rectangle around it.
    /// Returns how many pixels were drawn.
    unsafe fn draw_region(&self, device: HDC, region: HRGN, around: RECT, on_window: bool) -> i64 {
        let parts = parts_to_draw(&region_rects(region), around);
        let client = self.client();
        let mut drawn = 0;
        self.draw(device, &parts, on_window);
        for part in &parts {
            drawn += area_of(&RECT { left: part.left.max(client.left), top: part.top.max(client.top), right: part.right.min(client.right), bottom: part.bottom.min(client.bottom) });
        }
        drawn
    }
}

/// `region` of a window of the class drawn on `device` as its paint draws it on the window, for a test that measures what drawing costs: the pixels drawn.
pub unsafe fn draw_region(window: HWND, device: HDC, region: HRGN) -> i64 {
    let Some(host) = host_of(window) else { return 0 };
    let mut around = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    windows_sys::Win32::Graphics::Gdi::GetRgnBox(region, &mut around);
    host.draw_region(device, region, around, true)
}

/// For a test that follows what the window draws (`frametrace`).
fn dirty(window: HWND, area: RECT) {
    crate::frametrace::dirty(window as isize, [area.left, area.top, area.right, area.bottom]);
}

/// The host of a window of the class, once its services are there.
unsafe fn host_of<'a>(window: HWND) -> Option<&'a Host> {
    if !is_of_class(window) {
        return None;
    }
    let this = GetWindowLongPtrW(window, 0) as *mut Host;
    (!this.is_null() && !(*this).services.get().is_null()).then(|| &*this)
}

/// What the services of a window of the class have asked to have drawn while it drew nothing, so far.
pub unsafe fn missed(window: HWND) -> Option<RECT> {
    host_of(window).and_then(|host| host.missed.get())
}

/// What is missed goes back to `area`: what the services asked for since is the caller's to draw, as it knows better than they do what changed.
pub unsafe fn set_missed(window: HWND, area: Option<RECT>) {
    if let Some(host) = host_of(window) {
        host.missed.set(area);
    }
}

unsafe fn host<'a>(this: *mut Host) -> &'a Host {
    &*this
}

unsafe extern "system" fn query_interface(this: *mut Host, iid: *const GUID, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_NOINTERFACE;
    }
    if [IID_IUNKNOWN, IID_ITEXTHOST, IID_ITEXTHOST2].contains(&*iid) {
        *out = this.cast();
        add_ref(this);
        return S_OK;
    }
    *out = std::ptr::null_mut();
    E_NOINTERFACE
}

/// The window owns the host, and lets it go after the text services: these only count.
unsafe extern "system" fn add_ref(this: *mut Host) -> u32 {
    let host = host(this);
    host.refs.set(host.refs.get() + 1);
    host.refs.get()
}

unsafe extern "system" fn release(this: *mut Host) -> u32 {
    let host = host(this);
    host.refs.set(host.refs.get().saturating_sub(1));
    host.refs.get()
}

unsafe extern "system" fn get_dc(this: *mut Host) -> HDC {
    GetDC(host(this).window)
}

unsafe extern "system" fn release_dc(this: *mut Host, device: HDC) -> i32 {
    ReleaseDC(host(this).window, device)
}

unsafe extern "system" fn show_scroll_bar(this: *mut Host, bar: i32, show: i32) -> i32 {
    ShowScrollBar(host(this).window, bar as _, show)
}

unsafe extern "system" fn enable_scroll_bar(this: *mut Host, bar: i32, arrows: i32) -> i32 {
    EnableScrollBar(host(this).window, bar as _, arrows as _)
}

/// The range, with the page the text services have now: they give only the range, and a bar's thumb is the page's share of it.
unsafe extern "system" fn set_scroll_range(this: *mut Host, bar: i32, least: i32, most: i32, redraw: i32) -> i32 {
    let host = host(this);
    let mut info: SCROLLINFO = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<SCROLLINFO>() as u32;
    info.fMask = SIF_RANGE | SIF_PAGE;
    if host.style() & ES_DISABLENOSCROLL != 0 {
        info.fMask |= SIF_DISABLENOSCROLL;
    }
    if bar == SB_VERT as i32 && !host.services.get().is_null() {
        let call: unsafe extern "system" fn(*mut c_void, *mut i32, *mut i32, *mut i32, *mut i32, *mut i32) -> i32 = host.slot(slot::GET_VSCROLL);
        let mut page = 0;
        call(host.services.get(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), &mut page, std::ptr::null_mut());
        info.nPage = page.max(0) as u32;
    }
    info.nMin = least;
    info.nMax = most;
    SetScrollInfo(host.window, bar as _, &info, redraw);
    // (text past an edge that had none, or none past one that had: no scroll says so)
    if bar == SB_VERT as i32 && host.fade.get() > 0 && host.goes_on() != host.faded.get() {
        host.bands_again(0);
    }
    1
}

unsafe extern "system" fn set_scroll_pos(this: *mut Host, bar: i32, position: i32, redraw: i32) -> i32 {
    SetScrollPos(host(this).window, bar as _, position, redraw);
    1
}

unsafe extern "system" fn invalidate_rect(this: *mut Host, area: *const RECT, erase: i32) {
    let host = host(this);
    let place = if area.is_null() { host.client() } else { *area };
    let hidden = IsWindowVisible(host.window) == 0;
    if hidden {
        host.missing(place);
    } else {
        dirty(host.window, place);
    }
    if crate::ui::test_log_on() {
        crate::ui::test_log(&format!("invalidate {},{},{},{}{}", place.left, place.top, place.right, place.bottom, if hidden { " hidden" } else { "" }));
    }
    InvalidateRect(host.window, area, erase);
}

unsafe extern "system" fn view_change(this: *mut Host, update: i32) {
    if update != 0 {
        UpdateWindow(host(this).window);
    }
}

/// The caret: solid, as wide as Windows's setting for text cursors at the window's DPI, as tall as the line. In D2D mode what the text
/// services give for its picture is no bitmap (they leave the drawing of a caret to the host), and a caret made of it showed nothing.
unsafe extern "system" fn create_caret(this: *mut Host, bitmap: HBITMAP, _width: i32, height: i32) -> i32 {
    let window = host(this).window;
    let picture = if !bitmap.is_null() && GetObjectType(bitmap) == OBJ_BITMAP as u32 { bitmap } else { std::ptr::null_mut() };
    let mut setting: u32 = 1;
    SystemParametersInfoW(SPI_GETCARETWIDTH, 0, std::ptr::addr_of_mut!(setting).cast(), 0);
    let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(window).max(96);
    let width = ((setting.max(1) * dpi + 48) / 96).max(1) as i32;
    CreateCaret(window, picture, width, height)
}

/// A text that is only read (the conversation) shows no caret: it is read and selected, never typed in, and a caret blinking in it was in the way (the
/// owner, 2026-11-22). Its selection is drawn as before.
unsafe extern "system" fn show_caret(this: *mut Host, show: i32) -> i32 {
    let host = host(this);
    if show != 0 && host.style() & ES_READONLY == 0 { ShowCaret(host.window) } else { HideCaret(host.window) }
}
unsafe extern "system" fn set_caret_pos(_this: *mut Host, x: i32, y: i32) -> i32 {
    SetCaretPos(x, y)
}

unsafe extern "system" fn set_timer(this: *mut Host, id: u32, milliseconds: u32) -> i32 {
    i32::from(SetTimer(host(this).window, id as usize, milliseconds, None) != 0)
}

unsafe extern "system" fn kill_timer(this: *mut Host, id: u32) {
    KillTimer(host(this).window, id as usize);
}

/// Pixels moved by as much as the text: where the window draws nothing, none move, and all of it is to be drawn once it does.
unsafe extern "system" fn scroll_window_ex(this: *mut Host, dx: i32, dy: i32, scroll: *const RECT, clip: *const RECT, region: HRGN, update: *mut RECT, flags: u32) {
    let host = host(this);
    if IsWindowVisible(host.window) == 0 {
        host.missing(host.client());
    } else if crate::frametrace::on() {
        crate::frametrace::moved(host.window as isize, dx, dy);
        // (what the pixels moved away from, as the system would ask for it)
        let moved = if scroll.is_null() { host.client() } else { *scroll };
        let within = if clip.is_null() { moved } else { *clip };
        let area = RECT { left: moved.left.max(within.left), top: moved.top.max(within.top), right: moved.right.min(within.right), bottom: moved.bottom.min(within.bottom) };
        if dy != 0 {
            dirty(host.window, if dy < 0 { RECT { top: (area.bottom + dy).max(area.top), ..area } } else { RECT { bottom: (area.top + dy).min(area.bottom), ..area } });
        }
        if dx != 0 {
            dirty(host.window, if dx < 0 { RECT { left: (area.right + dx).max(area.left), ..area } } else { RECT { right: (area.left + dx).min(area.right), ..area } });
        }
    }
    ScrollWindowEx(host.window, dx, dy, scroll, clip, region, update, flags as _);
    if crate::ui::test_log_on() {
        crate::ui::test_log(&format!("blit dx={dx} dy={dy}"));
    }
    // (what is drawn over the text, the icons and the controls of the cards, is drawn in its paint and moves with its pixels: the band it uncovers is drawn with its own)
    if dy != 0 {
        host.bands_again(dy.abs());
    }
}

unsafe extern "system" fn set_capture(this: *mut Host, capture: i32) {
    if capture != 0 {
        SetCapture(host(this).window);
    } else {
        ReleaseCapture();
    }
}

unsafe extern "system" fn set_focus(this: *mut Host) {
    SetFocus(host(this).window);
}

/// None is asked for with each character typed, to hide the pointer until it moves. It was then gone over all of the app, and for as long as the answer to what was typed took: it stays.
unsafe extern "system" fn set_cursor(_this: *mut Host, cursor: HCURSOR, _text: i32) {
    if !cursor.is_null() {
        SetCursor(cursor);
    }
}

unsafe extern "system" fn screen_to_client(this: *mut Host, point: *mut POINT) -> i32 {
    ScreenToClient(host(this).window, point)
}

unsafe extern "system" fn client_to_screen(this: *mut Host, point: *mut POINT) -> i32 {
    ClientToScreen(host(this).window, point)
}

unsafe extern "system" fn activate(_this: *mut Host, old: *mut i32) -> i32 {
    if !old.is_null() {
        *old = 0;
    }
    S_OK
}

unsafe extern "system" fn deactivate(_this: *mut Host, _new: i32) -> i32 {
    S_OK
}

unsafe extern "system" fn get_client_rect(this: *mut Host, area: *mut RECT) -> i32 {
    *area = host(this).text_rect();
    S_OK
}

/// None: the text's rectangle is the client one the services are given.
unsafe extern "system" fn get_view_inset(_this: *mut Host, inset: *mut RECT) -> i32 {
    *inset = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    S_OK
}

unsafe extern "system" fn get_char_format(this: *mut Host, format: *mut *const c_void) -> i32 {
    *format = host(this).char_format.get().cast();
    S_OK
}

unsafe extern "system" fn get_para_format(this: *mut Host, format: *mut *const c_void) -> i32 {
    *format = host(this).para_format.get().cast();
    S_OK
}

/// The window's colour is the page's, as EM_SETBKGNDCOLOR set it: a windowless RichEdit is told it by its host, not by that message.
unsafe extern "system" fn get_sys_color(this: *mut Host, index: i32) -> u32 {
    if index == COLOR_WINDOW {
        return host(this).background.get();
    }
    GetSysColor(index as _)
}

unsafe extern "system" fn get_back_style(_this: *mut Host, style: *mut i32) -> i32 {
    *style = 1; // TXTBACK_OPAQUE
    S_OK
}

unsafe extern "system" fn get_max_length(_this: *mut Host, length: *mut u32) -> i32 {
    *length = u32::MAX; // INFINITE: EM_EXLIMITTEXT says
    S_OK
}

unsafe extern "system" fn get_scroll_bars(this: *mut Host, bars: *mut u32) -> i32 {
    *bars = host(this).style() & (WS_VSCROLL | WS_HSCROLL | ES_AUTOVSCROLL | ES_AUTOHSCROLL | ES_DISABLENOSCROLL);
    S_OK
}

unsafe extern "system" fn get_password_char(_this: *mut Host, _character: *mut u16) -> i32 {
    S_FALSE
}

unsafe extern "system" fn get_accelerator_pos(_this: *mut Host, position: *mut i32) -> i32 {
    *position = -1;
    S_OK
}

/// Not given: the text is at its own size, not zoomed to an extent.
unsafe extern "system" fn get_extent(_this: *mut Host, _extent: *mut SIZE) -> i32 {
    E_NOTIMPL
}

/// The default format, kept for when the services ask again.
unsafe extern "system" fn on_char_format_change(this: *mut Host, format: *const c_void) -> i32 {
    keep_format(format, host(this).char_format.get().cast(), 116);
    S_OK
}

unsafe extern "system" fn on_para_format_change(this: *mut Host, format: *const c_void) -> i32 {
    keep_format(format, host(this).para_format.get().cast(), 188);
    S_OK
}

unsafe fn keep_format(given: *const c_void, kept: *mut u8, room: usize) {
    if given.is_null() || given == kept.cast_const().cast() {
        return;
    }
    let size = (*(given as *const u32) as usize).min(room);
    std::ptr::copy(given as *const u8, kept, size);
}

unsafe extern "system" fn get_property_bits(this: *mut Host, mask: u32, bits: *mut u32) -> i32 {
    *bits = host(this).property_bits() & mask;
    S_OK
}

/// To the parent, as a RichEdit window says them: those with a structure as WM_NOTIFY, filled in as from this window, and the rest as WM_COMMAND.
unsafe extern "system" fn notify(this: *mut Host, code: u32, data: *mut c_void) -> i32 {
    let host = host(this);
    let parent = GetParent(host.window);
    if parent.is_null() {
        return S_OK;
    }
    let id = GetDlgCtrlID(host.window);
    // (EN_CHANGE comes with a CHANGENOTIFY, which a window's parent is not given: below 0x700 a notification is a command, whatever comes with it)
    if code >= 0x0700 && !data.is_null() {
        let header = data as *mut windows_sys::Win32::UI::Controls::NMHDR;
        (*header).hwndFrom = host.window;
        (*header).idFrom = id as usize;
        (*header).code = code;
        if SendMessageW(parent, WM_NOTIFY, id as WPARAM, data as LPARAM) != 0 {
            return S_FALSE;
        }
    } else if code < 0x0700 {
        SendMessageW(parent, WM_COMMAND, ((code as usize) << 16) | (id as usize & 0xFFFF), host.window as LPARAM);
    }
    S_OK
}

/// The window's input context: what is composed with an IME goes into the text through it.
unsafe extern "system" fn imm_get_context(this: *mut Host) -> *mut c_void {
    windows_sys::Win32::UI::Input::Ime::ImmGetContext(host(this).window)
}

unsafe extern "system" fn imm_release_context(this: *mut Host, context: *mut c_void) {
    windows_sys::Win32::UI::Input::Ime::ImmReleaseContext(host(this).window, context);
}

unsafe extern "system" fn get_selection_bar_width(_this: *mut Host, width: *mut i32) -> i32 {
    *width = 0;
    S_OK
}

unsafe extern "system" fn is_double_click_pending(this: *mut Host) -> i32 {
    let mut message: MSG = std::mem::zeroed();
    PeekMessageW(&mut message, host(this).window, WM_LBUTTONDBLCLK, WM_LBUTTONDBLCLK, PM_NOREMOVE | PM_NOYIELD)
}

unsafe extern "system" fn get_window(this: *mut Host, window: *mut HWND) -> i32 {
    *window = host(this).window;
    S_OK
}

/// Left alone: nothing here takes the foreground from what the person is in.
unsafe extern "system" fn set_foreground_window(_this: *mut Host) -> i32 {
    S_OK
}

unsafe extern "system" fn get_palette(_this: *mut Host) -> *mut c_void {
    std::ptr::null_mut()
}

unsafe extern "system" fn get_east_asian_flags(_this: *mut Host, flags: *mut i32) -> i32 {
    *flags = 0;
    S_OK
}

unsafe extern "system" fn set_cursor2(_this: *mut Host, cursor: HCURSOR, _text: i32) -> HCURSOR {
    if cursor.is_null() { windows_sys::Win32::UI::WindowsAndMessaging::GetCursor() } else { SetCursor(cursor) }
}

unsafe extern "system" fn free_text_services_notification(_this: *mut Host) {}

unsafe extern "system" fn get_edit_style(_this: *mut Host, _item: u32, data: *mut u32) -> i32 {
    *data = 0;
    S_OK
}

unsafe extern "system" fn get_window_styles(this: *mut Host, style: *mut u32, extended: *mut u32) -> i32 {
    *style = host(this).style();
    *extended = GetWindowLongPtrW(host(this).window, GWL_EXSTYLE) as u32;
    S_OK
}

unsafe extern "system" fn show_drop_caret(_this: *mut Host, _show: i32, _device: HDC, _area: *const RECT) -> i32 {
    E_NOTIMPL
}

unsafe extern "system" fn destroy_caret(_this: *mut Host) -> i32 {
    DestroyCaret();
    S_OK
}

unsafe extern "system" fn get_horz_extent(_this: *mut Host, extent: *mut i32) -> i32 {
    *extent = 0;
    S_OK
}

/// The class, made once: its windows keep their host in their first extra slot.
pub unsafe fn register(instance: windows_sys::Win32::Foundation::HINSTANCE) {
    let name = crate::paint::wide(CLASS);
    let class = WNDCLASSW {
        style: CS_DBLCLKS,
        lpfnWndProc: Some(procedure),
        cbWndExtra: std::mem::size_of::<usize>() as i32,
        hInstance: instance,
        hCursor: LoadCursorW(std::ptr::null_mut(), IDC_IBEAM),
        lpszClassName: name.as_ptr(),
        ..std::mem::zeroed()
    };
    RegisterClassW(&class);
}

/// Whether the transcript, the composer and the panels' document are made this way: yes, unless DOGMIND_TEXTVIEW says 0 (Msftedit's
/// windows, drawn with GDI, as they were).
pub fn wanted() -> bool {
    std::env::var("DOGMIND_TEXTVIEW").map_or(true, |value| value != "0")
}

/// What a window of this class is called in UI Automation, in English. Nothing for one of another class.
pub unsafe fn set_name(window: HWND, name: &'static str) {
    let host = GetWindowLongPtrW(window, 0) as *const Host;
    if !host.is_null() && is_of_class(window) {
        (*host).name.set(name);
    }
}

/// The text of a window of this class fades into the page over `dips` at an edge it goes on past. Nothing for one of another class.
pub unsafe fn fade_edges(window: HWND, dips: i32) {
    let host = GetWindowLongPtrW(window, 0) as *const Host;
    if !host.is_null() && is_of_class(window) {
        (*host).fade.set(dips);
        InvalidateRect(window, std::ptr::null(), 0);
    }
}

/// Clamps the vertical scroll position of `window` (either our windowless `textview` or a fallback `RICHEDIT50W`)
/// so expanding the composer after pasting multi-line text pulls earlier lines back into view instead of leaving
/// only the last line at the top above blank space.
pub unsafe fn clamp_scroll(window: HWND) {
    let host = GetWindowLongPtrW(window, 0) as *const Host;
    if !host.is_null() && is_of_class(window) {
        (*host).page_changed();
        return;
    }
    let mut info: SCROLLINFO = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<SCROLLINFO>() as u32;
    info.fMask = SIF_RANGE | SIF_PAGE | SIF_POS;
    if GetScrollInfo(window, SB_VERT, &mut info) == 0 {
        return;
    }
    let max_pos = (info.nMax + 1 - info.nPage as i32).max(info.nMin).max(0);
    let mut pos = POINT { x: 0, y: 0 };
    SendMessageW(window, WM_USER + 221, 0, std::ptr::addr_of_mut!(pos) as LPARAM); // EM_GETSCROLLPOS
    if pos.y > max_pos {
        pos.y = max_pos;
        SendMessageW(window, WM_USER + 222, 0, std::ptr::addr_of_mut!(pos) as LPARAM); // EM_SETSCROLLPOS
    }
}

/// (a test's way to see Japanese composed in a window of this class, with no keyboard: this message, registered, sent to it)
#[cfg(debug_assertions)]
fn test_ime_message() -> u32 {
    static MESSAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(crate::paint::wide("DogmindTestIme").as_ptr()) })
}

/// The window takes the focus of its own thread, and its input context composes にほんご: shown as it is composed (0), settled (1), or
/// given up (2).
#[cfg(debug_assertions)]
unsafe fn test_ime(window: HWND, step: WPARAM) {
    use windows_sys::Win32::UI::Input::Ime::{ImmGetContext, ImmNotifyIME, ImmReleaseContext, ImmSetCompositionStringW, ImmSetOpenStatus, CPS_CANCEL, CPS_COMPLETE, NI_COMPOSITIONSTR, SCS_SETSTR};
    SetFocus(window);
    let context = ImmGetContext(window);
    if context.is_null() {
        return;
    }
    match step {
        0 => {
            ImmSetOpenStatus(context, 1);
            let text: Vec<u16> = "にほんご".encode_utf16().collect();
            ImmSetCompositionStringW(context, SCS_SETSTR, text.as_ptr().cast(), (text.len() * 2) as u32, std::ptr::null(), 0);
        }
        1 => {
            ImmNotifyIME(context, NI_COMPOSITIONSTR, CPS_COMPLETE, 0);
        }
        _ => {
            ImmNotifyIME(context, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
        }
    }
    ImmReleaseContext(window, context);
}

unsafe fn is_of_class(window: HWND) -> bool {
    let mut class = [0u16; 16];
    let length = GetClassNameW(window, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
    String::from_utf16_lossy(&class[..length]) == CLASS
}

unsafe extern "system" fn procedure(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let this = GetWindowLongPtrW(window, 0) as *mut Host;
    match message {
        WM_NCCREATE => {
            SetWindowLongPtrW(window, 0, Box::into_raw(Box::new(Host::new(window))) as isize);
            return DefWindowProcW(window, message, wparam, lparam);
        }
        WM_CREATE => return if !this.is_null() && (*this).start() { 0 } else { -1 },
        WM_NCDESTROY => {
            if !this.is_null() {
                SetWindowLongPtrW(window, 0, 0);
                (*this).stop();
                drop(Box::from_raw(this));
            }
            return DefWindowProcW(window, message, wparam, lparam);
        }
        _ => {}
    }
    if this.is_null() || (*this).services.get().is_null() {
        return DefWindowProcW(window, message, wparam, lparam);
    }
    let host = &*this;
    #[cfg(debug_assertions)]
    if message == test_ime_message() {
        test_ime(window, wparam);
        return 0;
    }
    match message {
        WM_PAINT => {
            // (the update region, as it is before BeginPaint takes it)
            let region = windows_sys::Win32::Graphics::Gdi::CreateRectRgn(0, 0, 0, 0);
            windows_sys::Win32::Graphics::Gdi::GetUpdateRgn(window, region, 0);
            let mut paint: PAINTSTRUCT = std::mem::zeroed();
            let device = BeginPaint(window, &mut paint);
            host.draw_region(device, region, paint.rcPaint, true);
            EndPaint(window, &paint);
            DeleteObject(region);
            return 0;
        }
        WM_PRINTCLIENT => {
            host.draw(wparam as HDC, &[host.client()], false);
            return 0;
        }
        WM_ERASEBKGND => return 1,
        WM_GETOBJECT if lparam as i32 == windows::Win32::UI::Accessibility::UiaRootObjectId => {
            if let Some(root) = access::root(host) {
                return access::give(window, wparam, lparam, &root);
            }
        }
        WM_DESTROY => access::let_go(host),
        WM_SIZE => {
            host.rect_changed();
            InvalidateRect(window, std::ptr::null(), 0);
            dirty(window, host.client());
            return 0;
        }
        WM_SETCURSOR if wparam as HWND == window && (lparam & 0xFFFF) as u32 == HTCLIENT => {
            let mut point = POINT { x: 0, y: 0 };
            GetCursorPos(&mut point);
            ScreenToClient(window, &mut point);
            // OnTxSetCursor: DVASPECT_CONTENT, no device, the text's rectangle.
            let call: unsafe extern "system" fn(*mut c_void, u32, i32, *mut c_void, *mut c_void, HDC, HDC, *const RECT, i32, i32) -> i32 = host.slot(slot::SET_CURSOR);
            let rect = host.text_rect();
            call(host.services.get(), 1, -1, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), &rect, point.x, point.y);
            return 1;
        }
        WM_SETFOCUS => {
            host.call0(slot::UI_ACTIVATE);
        }
        WM_KILLFOCUS => {
            let (_, result) = host.send(message, wparam, lparam);
            host.call0(slot::UI_DEACTIVATE);
            return result;
        }
        EM_SETRECT | EM_SETRECTNP => {
            let given = lparam as *const RECT;
            let view = if given.is_null() {
                None
            } else if wparam == 1 {
                // (relative to the one there is)
                let (now, by) = (host.text_rect(), *given);
                Some(RECT { left: now.left + by.left, top: now.top + by.top, right: now.right + by.right, bottom: now.bottom + by.bottom })
            } else {
                Some(*given)
            };
            host.view.set(view);
            host.rect_changed();
            if message == EM_SETRECT {
                InvalidateRect(window, std::ptr::null(), 0);
                dirty(window, host.client());
            }
            return 0;
        }
        EM_GETRECT => {
            if lparam != 0 {
                *(lparam as *mut RECT) = host.text_rect();
            }
            return 0;
        }
        EM_SETBKGNDCOLOR => {
            let was = host.background.replace(if wparam != 0 { GetSysColor(COLOR_WINDOW) } else { lparam as u32 });
            host.bits_changed(BACKSTYLECHANGE);
            InvalidateRect(window, std::ptr::null(), 0);
            return was as LRESULT;
        }
        WM_DPICHANGED_AFTERPARENT => {
            // (laid out again at the new size of things, as when the rect changes: drawing reads the DPI each time, and the layout did not)
            if !host.services.get().is_null() {
                host.lay_out();
            }
            InvalidateRect(window, std::ptr::null(), 0);
            return 0;
        }
        EM_SETREADONLY => {
            let style = host.style();
            let style = if wparam != 0 { style | ES_READONLY } else { style & !ES_READONLY };
            SetWindowLongPtrW(window, GWL_STYLE, style as isize);
            host.bits_changed(READONLY);
            return 1;
        }
        WM_STYLECHANGED => {
            host.bits_changed(PROPERTIES | SCROLLBARCHANGE);
        }
        EM_SETTEXTMODE => {
            let (_, result) = host.send(message, wparam, lparam);
            if result == 0 {
                host.plain.set(wparam & TM_PLAINTEXT != 0);
            }
            return result;
        }
        WM_SETREDRAW => {
            // The window keeps its visible bit off meanwhile, as any does; turned on, it is visible before the services hear of it, and what
            // they asked to have drawn while it was not is asked again. So is what waited to be drawn before: turned off, the window forgets it.
            if wparam == 0 && IsWindowVisible(window) != 0 {
                let mut waiting = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                if windows_sys::Win32::Graphics::Gdi::GetUpdateRect(window, &mut waiting, 0) != 0 {
                    host.missing(waiting);
                }
            }
            let result = DefWindowProcW(window, message, wparam, lparam);
            host.send(message, wparam, lparam);
            if wparam != 0 {
                if let Some(missed) = host.missed.take() {
                    InvalidateRect(window, &missed, 0);
                    dirty(window, missed);
                }
            }
            return result;
        }
        _ => {}
    }
    let touched = emoji::touched(host, message, wparam);
    let (said, result) = host.send(message, wparam, lparam);
    if let Some(touched) = touched {
        emoji::in_their_face(host, touched);
    }
    if said == S_FALSE {
        DefWindowProcW(window, message, wparam, lparam)
    } else {
        result
    }
}

/// The face shipped beside the app, for the text services too, on a Windows that has no copy of its own, with nothing installed. They
/// find a face by its name in DirectWrite's system collection, which the fonts GDI holds for this process alone are not in: there it
/// was Yu Gothic for the Japanese and Calibri for the rest. The process has one shared DirectWrite factory, and theirs is it; it is
/// given a table of its own, whose GetSystemFontCollection answers with Windows's fonts and the shipped files in one collection. The
/// fonts stay where they are, and nothing outside this process knows. Where anything here is not as it was found to be, nothing is
/// changed, and they draw as before.
mod lent {
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::OnceLock;

    use windows::core::{Interface, BOOL, HRESULT, HSTRING};
    use windows::Win32::Graphics::DirectWrite::*;

    const PLAIN: usize = std::mem::offset_of!(IDWriteFactory_Vtbl, GetSystemFontCollection) / size_of::<usize>();
    const THIRD: usize = std::mem::offset_of!(IDWriteFactory3_Vtbl, GetSystemFontCollection) / size_of::<usize>();
    /// No factory's table is longer: the walk along one stops here whatever it finds.
    const MOST: usize = 512;

    static WAS_THIRD: AtomicUsize = AtomicUsize::new(0);
    /// The collection, as each of the two asks for it, held for as long as the app runs.
    static PLAIN_ONE: AtomicUsize = AtomicUsize::new(0);
    static THIRD_ONE: AtomicUsize = AtomicUsize::new(0);

    /// The shipped face, beside the app (or fetched, for a build that was not packaged), lent before the first text services are made.
    pub fn the_shipped_face() -> bool {
        let Some(folder) = crate::paint::font_folders().into_iter().find(|folder| crate::paint::BUNDLED_FILES.iter().all(|file| folder.join(file).is_file())) else { return false };
        let files: Vec<PathBuf> = crate::paint::BUNDLED_FILES.iter().map(|file| folder.join(file)).collect();
        lend(&files, crate::paint::BUNDLED_FACE)
    }

    /// `family`, in `files`, to every user of the shared factory, once for the process: whether it is lent. Not where Windows has it.
    pub fn lend(files: &[PathBuf], family: &str) -> bool {
        static DONE: OnceLock<bool> = OnceLock::new();
        *DONE.get_or_init(|| unsafe { put_in(files, family).is_some() })
    }

    unsafe fn has(collection: &IDWriteFontCollection, family: &str) -> bool {
        let (mut index, mut exists) = (0u32, BOOL(0));
        collection.FindFamilyName(&HSTRING::from(family), &mut index, &mut exists).is_ok() && exists.as_bool()
    }

    unsafe fn put_in(files: &[PathBuf], family: &str) -> Option<()> {
        if files.is_empty() {
            return None;
        }
        let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        let mut system = None;
        factory.GetSystemFontCollection(&mut system, false).ok()?;
        if has(system.as_ref()?, family) {
            return None;
        }
        let newer: IDWriteFactory6 = factory.cast().ok()?;
        let builder = newer.CreateFontSetBuilder().ok()?;
        for file in files {
            builder.AddFontFile(&HSTRING::from(file.as_os_str())).ok()?;
        }
        builder.AddFontSet(&newer.GetSystemFontSet(false).ok()?).ok()?;
        let merged: IDWriteFontCollection1 = newer.CreateFontCollectionFromFontSet(&builder.CreateFontSet().ok()?, DWRITE_FONT_FAMILY_MODEL_WEIGHT_STRETCH_STYLE).ok()?.cast().ok()?;
        let plain: IDWriteFontCollection = merged.cast().ok()?;
        if !has(&plain, family) {
            return None;
        }
        let object = factory.as_raw();
        let table = *(object as *const *const usize);
        let length = length_of(table)?;
        if length <= PLAIN {
            return None;
        }
        let mut copy: Vec<usize> = (0..length).map(|at| *table.add(at)).collect();
        copy[PLAIN] = plain_collection as unsafe extern "system" fn(*mut c_void, *mut *mut c_void, BOOL) -> HRESULT as usize;
        if length > THIRD {
            WAS_THIRD.store(copy[THIRD], Ordering::Relaxed);
            copy[THIRD] = third_collection as unsafe extern "system" fn(*mut c_void, BOOL, *mut *mut c_void, BOOL) -> HRESULT as usize;
        }
        PLAIN_ONE.store(plain.into_raw() as usize, Ordering::Relaxed);
        THIRD_ONE.store(merged.into_raw() as usize, Ordering::Relaxed);
        *(object as *mut *const usize) = Box::leak(copy.into_boxed_slice()).as_ptr();
        // (the factory stays, and so its table: one made again, after the last user let it go, would have Windows's)
        std::mem::forget(factory);
        Some(())
    }

    /// How many slots the table has: as many as lead into DirectWrite's code, from the first, as every one of them does. A slot or two
    /// past its end that happens to as well is copied and never called; one short of it would be called and lead nowhere.
    unsafe fn length_of(table: *const usize) -> Option<usize> {
        let module = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(windows::core::w!("dwrite.dll").as_ptr()) as usize;
        if module == 0 {
            return None;
        }
        let header = module + *((module + 0x3C) as *const u32) as usize;
        // (SizeOfImage, in the optional header after the file header)
        let end = module + *((header + 24 + 56) as *const u32) as usize;
        let length = (0..MOST).take_while(|at| (module..end).contains(&*table.add(*at))).count();
        (length > 0).then_some(length)
    }

    unsafe fn give(kept: &AtomicUsize, out: *mut *mut c_void) -> HRESULT {
        if out.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        let raw = kept.load(Ordering::Relaxed) as *mut c_void;
        let Some(held) = windows::core::IUnknown::from_raw_borrowed(&raw) else { return windows::Win32::Foundation::E_FAIL };
        *out = held.clone().into_raw();
        HRESULT(0)
    }

    unsafe extern "system" fn plain_collection(_this: *mut c_void, out: *mut *mut c_void, _check: BOOL) -> HRESULT {
        give(&PLAIN_ONE, out)
    }

    unsafe extern "system" fn third_collection(this: *mut c_void, downloadable: BOOL, out: *mut *mut c_void, check: BOOL) -> HRESULT {
        // (the fonts Windows could fetch are not in the merged one: who asks for them gets Windows's own)
        if downloadable.as_bool() {
            let was: unsafe extern "system" fn(*mut c_void, BOOL, *mut *mut c_void, BOOL) -> HRESULT = std::mem::transmute(WAS_THIRD.load(Ordering::Relaxed));
            return was(this, downloadable, out, check);
        }
        give(&THIRD_ONE, out)
    }
}

/// Colour glyphs, where the text services draw outlines only: for the time they draw, the target's table is a copy of its own whose
/// DrawGlyphRun asks DirectWrite for the run's colour layers and draws those, as Direct2D does for text it is given to lay out. The copy is
/// the target's (one for its class, made once); everything else in it is the target's own.
mod color {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use windows::core::Interface;
    use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
    use windows::Win32::Graphics::Direct2D::{ID2D1Brush, ID2D1DeviceContext4, ID2D1RenderTarget, ID2D1RenderTarget_Vtbl, ID2D1SolidColorBrush, D2D1_COLOR_BITMAP_GLYPH_SNAP_OPTION_DEFAULT};
    use windows::Win32::Graphics::DirectWrite::*;
    use windows_numerics::{Matrix3x2, Vector2};

    type Glyphs = unsafe extern "system" fn(*mut c_void, Vector2, *const DWRITE_GLYPH_RUN, *mut c_void, DWRITE_MEASURING_MODE);

    const SLOT: usize = std::mem::offset_of!(ID2D1RenderTarget_Vtbl, DrawGlyphRun) / std::mem::size_of::<usize>();
    /// The slots copied: the DC render target's 58, and a few after them.
    const COPIED: usize = 64;

    /// DrawGlyphRun as the target has it.
    static PLAIN: AtomicUsize = AtomicUsize::new(0);

    thread_local! {
        /// Each table of a target's class, and the copy of it that draws in colour.
        static TABLES: RefCell<Vec<(usize, &'static [usize])>> = const { RefCell::new(Vec::new()) };
        static WRITE: RefCell<Option<Option<IDWriteFactory4>>> = const { RefCell::new(None) };
    }

    /// The target's table, swapped for the copy that draws in colour; the one it had, to put back.
    pub unsafe fn on(target: *mut c_void) -> *const usize {
        let old = *(target as *const *const usize);
        let copy = TABLES.with(|tables| {
            let mut tables = tables.borrow_mut();
            if let Some((_, copy)) = tables.iter().find(|(table, _)| *table == old as usize) {
                return copy.as_ptr();
            }
            let mut copy: Vec<usize> = (0..COPIED).map(|index| *old.add(index)).collect();
            PLAIN.store(copy[SLOT], Ordering::Relaxed);
            copy[SLOT] = draw_glyph_run as Glyphs as usize;
            // (kept for good: the text services may hold the target, and call it, after this host is gone)
            let copy: &'static [usize] = Box::leak(copy.into_boxed_slice());
            tables.push((old as usize, copy));
            copy.as_ptr()
        });
        *(target as *mut *const usize) = copy;
        old
    }

    pub unsafe fn off(target: *mut c_void, old: *const usize) {
        *(target as *mut *const usize) = old;
    }

    fn write() -> Option<IDWriteFactory4> {
        WRITE.with(|cell| cell.borrow_mut().get_or_insert_with(|| unsafe { DWriteCreateFactory::<IDWriteFactory4>(DWRITE_FACTORY_TYPE_SHARED).ok() }).clone())
    }

    #[cfg(test)]
    thread_local! {
        pub static DRAWN_IN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    unsafe extern "system" fn draw_glyph_run(this: *mut c_void, origin: Vector2, run: *const DWRITE_GLYPH_RUN, brush: *mut c_void, mode: DWRITE_MEASURING_MODE) {
        #[cfg(test)]
        if let Some(face) = (*run).fontFace.as_ref().and_then(|face| face.cast::<IDWriteFontFace3>().ok()) {
            if let Ok(names) = face.GetFamilyNames() {
                let length = names.GetStringLength(0).unwrap_or(0);
                let mut name = vec![0u16; length as usize + 1];
                let _ = names.GetString(0, &mut name);
                DRAWN_IN.with(|drawn| drawn.borrow_mut().push(String::from_utf16_lossy(&name[..length as usize])));
            }
        }
        let plain: Glyphs = std::mem::transmute(PLAIN.load(Ordering::Relaxed));
        if !in_colour(this, origin, run, brush, mode, plain) && !in_emoji_face(this, origin, run, brush, mode, plain) {
            plain(this, origin, run, brush, mode);
        }
    }

    thread_local! {
        /// The faces runs came in, each with what its emoji glyphs stand for, where it is Segoe UI Symbol. Each is held, so that no other face
        /// comes to have its address while it is here.
        static FACES: RefCell<Vec<(IDWriteFontFace, Option<Rc<HashMap<u16, u32>>>)>> = const { RefCell::new(Vec::new()) };
        static EMOJI: RefCell<Option<Option<IDWriteFontFace>>> = const { RefCell::new(None) };
    }

    /// The emoji in Segoe UI Symbol, by glyph: what each stands for. None for any other face.
    unsafe fn symbol_emoji(face: &IDWriteFontFace) -> Option<Rc<HashMap<u16, u32>>> {
        FACES.with(|faces| {
            let mut faces = faces.borrow_mut();
            if let Some((_, found)) = faces.iter().find(|(held, _)| held.as_raw() == face.as_raw()) {
                return found.clone();
            }
            let family = face.cast::<IDWriteFontFace3>().ok().and_then(|face| face.GetFamilyNames().ok()).and_then(|names| {
                let mut name = [0u16; 64];
                names.GetString(0, &mut name).ok()?;
                Some(String::from_utf16_lossy(&name[..name.iter().position(|unit| *unit == 0).unwrap_or(64)]))
            });
            let found = (family.as_deref() == Some("Segoe UI Symbol")).then(|| {
                let points: Vec<u32> = (0x2300..=0x2BFF).chain(0x1F000..=0x1FAFF).filter(|point| super::emoji::is_emoji(*point)).collect();
                let mut glyphs = vec![0u16; points.len()];
                let _ = face.GetGlyphIndices(points.as_ptr(), points.len() as u32, glyphs.as_mut_ptr());
                let mut map = HashMap::new();
                for (glyph, point) in glyphs.into_iter().zip(points) {
                    if glyph != 0 {
                        map.entry(glyph).or_insert(point);
                    }
                }
                Rc::new(map)
            });
            if faces.len() >= 16 {
                faces.remove(0);
            }
            faces.push((face.clone(), found.clone()));
            found
        })
    }

    fn emoji_face() -> Option<IDWriteFontFace> {
        EMOJI.with(|cell| {
            cell.borrow_mut()
                .get_or_insert_with(|| unsafe {
                    let write: IDWriteFactory = write()?.cast().ok()?;
                    let mut collection: Option<IDWriteFontCollection> = None;
                    write.GetSystemFontCollection(&mut collection, false).ok()?;
                    let collection = collection?;
                    let (mut index, mut exists) = (0u32, windows::core::BOOL(0));
                    collection.FindFamilyName(windows::core::w!("Segoe UI Emoji"), &mut index, &mut exists).ok()?;
                    if !exists.as_bool() {
                        return None;
                    }
                    let font = collection.GetFontFamily(index).ok()?.GetFirstMatchingFont(DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL).ok()?;
                    font.CreateFontFace().ok()
                })
                .clone()
        })
    }

    /// A run in Segoe UI Symbol, where RichEdit sets emoji in a plain text (the composer), and no face can be set on a part of it: its emoji
    /// are drawn from Segoe UI Emoji, in colour, each where the run puts its glyph; the rest of it as it was. False where it has none.
    unsafe fn in_emoji_face(this: *mut c_void, origin: Vector2, run: *const DWRITE_GLYPH_RUN, brush: *mut c_void, mode: DWRITE_MEASURING_MODE, plain: Glyphs) -> bool {
        let run = &*run;
        let count = run.glyphCount as usize;
        // (right to left, or sideways, the places are not simply one after another)
        if count == 0 || run.bidiLevel & 1 != 0 || run.isSideways.as_bool() || run.glyphAdvances.is_null() {
            return false;
        }
        let Some(face) = run.fontFace.as_ref() else { return false };
        let Some(points) = symbol_emoji(face) else { return false };
        let glyphs = std::slice::from_raw_parts(run.glyphIndices, count);
        if !glyphs.iter().any(|glyph| points.contains_key(glyph)) {
            return false;
        }
        let Some(emoji) = emoji_face() else { return false };
        let advances = std::slice::from_raw_parts(run.glyphAdvances, count);
        let mut x = origin.X;
        let mut at = 0;
        while at < count {
            let coloured = points.contains_key(&glyphs[at]);
            let mut end = at;
            let mut width = 0.0;
            while end < count && points.contains_key(&glyphs[end]) == coloured {
                width += advances[end];
                end += 1;
            }
            let place = Vector2 { X: x, Y: origin.Y };
            let mut swapped: Vec<u16> = Vec::new();
            if coloured {
                let wanted: Vec<u32> = glyphs[at..end].iter().map(|glyph| points[glyph]).collect();
                swapped = vec![0u16; wanted.len()];
                if emoji.GetGlyphIndices(wanted.as_ptr(), wanted.len() as u32, swapped.as_mut_ptr()).is_err() {
                    swapped.clear();
                }
            }
            if !swapped.is_empty() {
                // Each emoji in the room its Symbol glyph had, which is narrower than Segoe UI Emoji's: at its own size where it fits, a little
                // smaller where it does not, and in the middle of it. At the run's size they stood over each other.
                let mut face_metrics = DWRITE_FONT_METRICS::default();
                emoji.GetMetrics(&mut face_metrics);
                let mut sizes = vec![DWRITE_GLYPH_METRICS::default(); swapped.len()];
                let known = face_metrics.designUnitsPerEm > 0 && emoji.GetDesignGlyphMetrics(swapped.as_ptr(), swapped.len() as u32, sizes.as_mut_ptr(), false).is_ok();
                let mut left = x;
                for (offset, glyph) in swapped.iter().enumerate() {
                    let room = advances[at + offset];
                    let natural = if known { sizes[offset].advanceWidth as f32 * run.fontEmSize / face_metrics.designUnitsPerEm as f32 } else { room };
                    // (no smaller than this: fitted whole, some were too small to make out; a little over their room reads better)
                    let scale = if natural > room && natural > 0.0 { (room / natural).max(0.85) } else { 1.0 };
                    let wide = natural * scale;
                    let one = DWRITE_GLYPH_RUN {
                        fontFace: std::mem::transmute_copy(&emoji),
                        fontEmSize: run.fontEmSize * scale,
                        glyphCount: 1,
                        glyphIndices: glyph,
                        glyphAdvances: &wide,
                        glyphOffsets: std::ptr::null(),
                        isSideways: run.isSideways,
                        bidiLevel: run.bidiLevel,
                    };
                    let place = Vector2 { X: left + (room - wide) / 2.0, Y: origin.Y };
                    if !in_colour(this, place, &one, brush, mode, plain) {
                        plain(this, place, &one, brush, mode);
                    }
                    left += room;
                }
                x += width;
                at = end;
                continue;
            }
            let (font, indices) = (face, glyphs[at..].as_ptr());
            let part = DWRITE_GLYPH_RUN {
                // (borrowed, not held: the part is gone before the run is)
                fontFace: std::mem::transmute_copy(font),
                fontEmSize: run.fontEmSize,
                glyphCount: (end - at) as u32,
                glyphIndices: indices,
                glyphAdvances: advances[at..].as_ptr(),
                glyphOffsets: if run.glyphOffsets.is_null() { std::ptr::null() } else { run.glyphOffsets.add(at) },
                isSideways: run.isSideways,
                bidiLevel: run.bidiLevel,
            };
            plain(this, place, &part, brush, mode);
            x += width;
            at = end;
        }
        true
    }

    /// The run in its colour layers. False where it has none (DWRITE_E_NOCOLOR), and is drawn as it was.
    unsafe fn in_colour(this: *mut c_void, origin: Vector2, run: *const DWRITE_GLYPH_RUN, brush: *mut c_void, mode: DWRITE_MEASURING_MODE, plain: Glyphs) -> bool {
        let (Some(write), Some(target)) = (write(), ID2D1RenderTarget::from_raw_borrowed(&this)) else { return false };
        let mut world = Matrix3x2::default();
        target.GetTransform(&mut world);
        let (mut dpi_x, mut dpi_y) = (96.0f32, 96.0f32);
        target.GetDpi(&mut dpi_x, &mut dpi_y);
        let (x, y) = (dpi_x / 96.0, dpi_y / 96.0);
        let device = DWRITE_MATRIX { m11: world.M11 * x, m12: world.M12 * y, m21: world.M21 * x, m22: world.M22 * y, dx: world.M31 * x, dy: world.M32 * y };
        let formats = DWRITE_GLYPH_IMAGE_FORMATS_TRUETYPE
            | DWRITE_GLYPH_IMAGE_FORMATS_CFF
            | DWRITE_GLYPH_IMAGE_FORMATS_COLR
            | DWRITE_GLYPH_IMAGE_FORMATS_SVG
            | DWRITE_GLYPH_IMAGE_FORMATS_PNG
            | DWRITE_GLYPH_IMAGE_FORMATS_JPEG
            | DWRITE_GLYPH_IMAGE_FORMATS_TIFF
            | DWRITE_GLYPH_IMAGE_FORMATS_PREMULTIPLIED_B8G8R8A8;
        let translated = write.TranslateColorGlyphRun(origin, run, None, formats, mode, Some(&device), 0);
        let Ok(runs) = translated else { return false };
        let context: Option<ID2D1DeviceContext4> = target.cast().ok();
        let mut solid: Option<ID2D1SolidColorBrush> = None;
        while runs.MoveNext().is_ok_and(|more| more.as_bool()) {
            let Ok(layer) = runs.GetCurrentRun() else { break };
            let layer = &*layer;
            let at = Vector2 { X: layer.Base.baselineOriginX, Y: layer.Base.baselineOriginY };
            let glyphs = &layer.Base.glyphRun;
            let format = layer.glyphImageFormat;
            if [DWRITE_GLYPH_IMAGE_FORMATS_PNG, DWRITE_GLYPH_IMAGE_FORMATS_JPEG, DWRITE_GLYPH_IMAGE_FORMATS_TIFF, DWRITE_GLYPH_IMAGE_FORMATS_PREMULTIPLIED_B8G8R8A8].contains(&format) {
                if let Some(context) = &context {
                    context.DrawColorBitmapGlyphRun(format, at, glyphs, layer.measuringMode, D2D1_COLOR_BITMAP_GLYPH_SNAP_OPTION_DEFAULT);
                }
            } else if format == DWRITE_GLYPH_IMAGE_FORMATS_SVG {
                if let Some(context) = &context {
                    context.DrawSvgGlyphRun(at, glyphs, ID2D1Brush::from_raw_borrowed(&brush), None, 0, layer.measuringMode);
                }
            } else {
                // (a layer of the palette's colour, or one in the text's own: 0xFFFF)
                let paint = if layer.Base.paletteIndex == 0xFFFF {
                    brush
                } else {
                    let tone = layer.Base.runColor;
                    let color = D2D1_COLOR_F { r: tone.r, g: tone.g, b: tone.b, a: tone.a };
                    match &solid {
                        Some(made) => made.SetColor(&color),
                        None => solid = target.CreateSolidColorBrush(&color, None).ok(),
                    }
                    solid.as_ref().map_or(brush, |made| made.as_raw())
                };
                plain(this, at, glyphs, paint, layer.measuringMode);
            }
        }
        true
    }
}

/// Emoji in Segoe UI Emoji, whose glyphs have colours: left to itself RichEdit sets them in Segoe UI Symbol, which has outlines only. Done
/// here, over what each message that writes or formats text touched, so that no format the app sets afterwards takes it away.
mod emoji {
    use std::ffi::c_void;

    use windows::core::GUID;
    use windows_sys::Win32::Foundation::WPARAM;
    use windows_sys::Win32::UI::WindowsAndMessaging::{WM_SETTEXT, WM_USER};

    use super::{slot, Host};

    const EM_REPLACESEL: u32 = 0xC2;
    const EM_EXGETSEL: u32 = WM_USER + 52;
    const EM_SETCHARFORMAT: u32 = WM_USER + 68;
    const EM_STREAMIN: u32 = WM_USER + 73;
    const EM_GETTEXTRANGE: u32 = WM_USER + 75;
    const EM_GETTEXTLENGTHEX: u32 = WM_USER + 95;
    const EM_SETTEXTEX: u32 = WM_USER + 97;
    const EM_GETOLEINTERFACE: u32 = WM_USER + 60;
    const EM_GETTEXTMODE: u32 = WM_USER + 90;
    // ITextDocument::Undo's counts that hold the undo list, and let it go on
    const TOM_SUSPEND: i32 = -9_999_995;
    const TOM_RESUME: i32 = -9_999_994;
    const IID_ITEXTDOCUMENT: GUID = GUID::from_u128(0x8cc497c0_a1df_11ce_8098_00aa0047be5d);
    const FACE: &str = "Segoe UI Emoji";
    /// How far before what was written the text is looked at: a sequence (a ZWJ, a skin tone) may be written in two pieces.
    const BEFORE: i32 = 16;

    /// What a message is about to touch.
    pub enum Touched {
        /// From here to where the caret is after it.
        From(i32),
        Selection,
        All,
    }

    unsafe fn selection(host: &Host) -> (i32, i32) {
        let mut range = [0i32; 2];
        host.send(EM_EXGETSEL, 0, range.as_mut_ptr() as isize);
        (range[0], range[1])
    }

    /// A plain text (TM_PLAINTEXT) has one format for all of it: a face set on its emoji would be set on every word. Its emoji take their
    /// colours where they are drawn (`color::in_emoji_face`).
    unsafe fn is_plain(host: &Host) -> bool {
        host.send(EM_GETTEXTMODE, 0, 0).1 & 1 != 0
    }

    pub unsafe fn touched(host: &Host, message: u32, wparam: WPARAM) -> Option<Touched> {
        if !matches!(message, EM_REPLACESEL | EM_SETTEXTEX | EM_STREAMIN | WM_SETTEXT | EM_SETCHARFORMAT) || is_plain(host) {
            return None;
        }
        match message {
            EM_REPLACESEL => Some(Touched::From(selection(host).0)),
            // SETTEXTEX: ST_SELECTION; STREAMIN: SFF_SELECTION
            EM_SETTEXTEX if wparam != 0 && *(wparam as *const u32) & 2 != 0 => Some(Touched::From(selection(host).0)),
            EM_STREAMIN if wparam & 0x8000 != 0 => Some(Touched::From(selection(host).0)),
            EM_SETTEXTEX | EM_STREAMIN | WM_SETTEXT => Some(Touched::All),
            // SCF_ALL, SCF_SELECTION
            EM_SETCHARFORMAT if wparam & 4 != 0 => Some(Touched::All),
            EM_SETCHARFORMAT if wparam & 1 != 0 => Some(Touched::Selection),
            _ => None,
        }
    }

    pub unsafe fn in_their_face(host: &Host, touched: Touched) {
        let (first, last) = match touched {
            Touched::From(first) => (first, selection(host).1),
            Touched::Selection => selection(host),
            Touched::All => {
                // GTL_NUMCHARS | GTL_PRECISE, in UTF-16
                let how = [8u32 | 2, 1200];
                (0, host.send(EM_GETTEXTLENGTHEX, how.as_ptr() as WPARAM, 0).1 as i32)
            }
        };
        if last <= first {
            return;
        }
        let first = (first - BEFORE).max(0);
        let mut units = vec![0u16; (last - first + 1) as usize];
        #[repr(C)]
        struct TextRange {
            first: i32,
            last: i32,
            text: *mut u16,
        }
        let mut asked = TextRange { first, last, text: units.as_mut_ptr() };
        let got = host.send(EM_GETTEXTRANGE, 0, std::ptr::addr_of_mut!(asked) as isize).1.clamp(0, (last - first) as isize) as usize;
        let runs = runs(&units[..got]);
        if runs.is_empty() {
            return;
        }
        let document = document(host);
        if document.is_null() {
            return;
        }
        let face = windows::core::BSTR::from(FACE);
        // (a face is no edit the person made: Ctrl+Z does not take it back first)
        let undo: unsafe extern "system" fn(*mut c_void, i32, *mut i32) -> i32 = std::mem::transmute(*(*(document as *const *const usize)).add(22));
        undo(document, TOM_SUSPEND, std::ptr::null_mut());
        host.unlocked.set(true);
        host.bits_changed(super::READONLY);
        for (start, end) in runs {
            set_face(document, first + start as i32, first + end as i32, &face);
        }
        host.unlocked.set(false);
        host.bits_changed(super::READONLY);
        undo(document, TOM_RESUME, std::ptr::null_mut());
    }

    unsafe fn document(host: &Host) -> *mut c_void {
        if host.document.get().is_null() {
            let mut ole: *mut c_void = std::ptr::null_mut();
            host.send(EM_GETOLEINTERFACE, 0, std::ptr::addr_of_mut!(ole) as isize);
            if !ole.is_null() {
                let table = *(ole as *const *const usize);
                let query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 = std::mem::transmute(*table);
                let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*table.add(slot::RELEASE));
                let mut document: *mut c_void = std::ptr::null_mut();
                if query(ole, &IID_ITEXTDOCUMENT, &mut document) >= 0 {
                    host.document.set(document);
                }
                release(ole);
            }
        }
        host.document.get()
    }

    /// ITextDocument::Range, ITextRange::GetFont, ITextFont::SetName: no selection moves, and nothing scrolls.
    unsafe fn set_face(document: *mut c_void, first: i32, last: i32, face: &windows::core::BSTR) {
        let call = |object: *mut c_void, index: usize| *(*(object as *const *const usize)).add(index);
        let range_of: unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> i32 = std::mem::transmute(call(document, 24));
        let mut range: *mut c_void = std::ptr::null_mut();
        if range_of(document, first, last, &mut range) < 0 || range.is_null() {
            return;
        }
        let font_of: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = std::mem::transmute(call(range, 18));
        let mut font: *mut c_void = std::ptr::null_mut();
        if font_of(range, &mut font) >= 0 && !font.is_null() {
            let set_name: unsafe extern "system" fn(*mut c_void, *const u16) -> i32 = std::mem::transmute(call(font, 37));
            set_name(font, std::mem::transmute_copy(face));
            let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(call(font, slot::RELEASE));
            release(font);
        }
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(call(range, slot::RELEASE));
        release(range);
    }

    /// Emoji presented as such without a selector, in the Basic Multilingual Plane (Unicode's Emoji_Presentation).
    const PRESENTED: &[(u32, u32)] = &[
        (0x231A, 0x231B), (0x23E9, 0x23EC), (0x23F0, 0x23F0), (0x23F3, 0x23F3), (0x25FD, 0x25FE), (0x2614, 0x2615), (0x2648, 0x2653),
        (0x267F, 0x267F), (0x2693, 0x2693), (0x26A1, 0x26A1), (0x26AA, 0x26AB), (0x26BD, 0x26BE), (0x26C4, 0x26C5), (0x26CE, 0x26CE),
        (0x26D4, 0x26D4), (0x26EA, 0x26EA), (0x26F2, 0x26F3), (0x26F5, 0x26F5), (0x26FA, 0x26FA), (0x26FD, 0x26FD), (0x2705, 0x2705),
        (0x270A, 0x270B), (0x2728, 0x2728), (0x274C, 0x274C), (0x274E, 0x274E), (0x2753, 0x2755), (0x2757, 0x2757), (0x2795, 0x2797),
        (0x27B0, 0x27B0), (0x27BF, 0x27BF), (0x2B1B, 0x2B1C), (0x2B50, 0x2B50), (0x2B55, 0x2B55),
    ];

    /// An emoji by itself, with no selector after it.
    pub fn is_emoji(point: u32) -> bool {
        (0x1F000..=0x1FAFF).contains(&point) || PRESENTED.iter().any(|(low, high)| (*low..=*high).contains(&point))
    }

    fn begins(point: u32, next: Option<u32>) -> bool {
        next == Some(0xFE0F) || is_emoji(point)
    }

    /// What goes on with the emoji before it: a joiner and what it joins, a selector, a keycap, a skin tone, a tag.
    fn goes_on(point: u32) -> bool {
        matches!(point, 0x200D | 0xFE0F | 0x20E3 | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F)
    }

    /// The emoji in these UTF-16 units, as runs of them: where each begins and ends, in units.
    pub fn runs(units: &[u16]) -> Vec<(usize, usize)> {
        // (a low surrogate at the start is the end of something cut off: skipped)
        let skip = usize::from(units.first().is_some_and(|unit| (0xDC00..0xE000).contains(unit)));
        let mut points: Vec<(usize, u32)> = Vec::new();
        let mut at = skip;
        for decoded in char::decode_utf16(units[skip..].iter().copied()) {
            let point = decoded.map_or(0xFFFD, u32::from);
            points.push((at, point));
            at += if point > 0xFFFF { 2 } else { 1 };
        }
        let end_of = |index: usize| points.get(index).map_or(units.len(), |(at, _)| *at);
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let mut index = 0;
        while index < points.len() {
            let (at, point) = points[index];
            let next = points.get(index + 1).map(|(_, point)| *point);
            if next == Some(0xFE0E) {
                // (asked to be text)
                index += 2;
                continue;
            }
            // (a joiner at the start goes on from what came before it, which was written earlier)
            if !begins(point, next) && !(index == 0 && goes_on(point)) {
                index += 1;
                continue;
            }
            let mut after = index + 1;
            let flag = (0x1F1E6..=0x1F1FF).contains(&point);
            while let Some(&(_, following)) = points.get(after) {
                if goes_on(following) {
                    after += 1;
                    if following == 0x200D && after < points.len() {
                        after += 1;
                    }
                } else if flag && after == index + 1 && (0x1F1E6..=0x1F1FF).contains(&following) {
                    after += 1;
                } else {
                    break;
                }
            }
            let (start, end) = (at, end_of(after));
            match runs.last_mut() {
                Some(last) if last.1 == start => last.1 = end,
                _ => runs.push((start, end)),
            }
            index = after;
        }
        runs
    }

    #[cfg(test)]
    mod tests {
        use super::runs;

        fn units(text: &str) -> Vec<u16> {
            text.encode_utf16().collect()
        }

        #[test]
        fn emoji_are_found_with_what_goes_on_with_them() {
            assert_eq!(runs(&units("abc")), vec![]);
            // 👋 is two units; ✨ one, presented as emoji by itself
            assert_eq!(runs(&units("hi 👋 x ✨")), vec![(3, 5), (8, 9)]);
            // a family, joined: one run
            let family = units("👨\u{200D}👩\u{200D}👧");
            assert_eq!(runs(&family), vec![(0, family.len())]);
            // a heart with its selector, a keycap, and a check mark left as text
            assert_eq!(runs(&units("❤\u{FE0F}")), vec![(0, 2)]);
            assert_eq!(runs(&units("1\u{FE0F}\u{20E3}")), vec![(0, 3)]);
            assert_eq!(runs(&units("✓ ✔")), vec![]);
            // asked to be text
            assert_eq!(runs(&units("☺\u{FE0E}")), vec![]);
            // a flag is two regional indicators
            assert_eq!(runs(&units("🇯🇵!")), vec![(0, 4)]);
            // the end of a pair cut off at the start, and a joiner that goes on from before
            assert_eq!(runs(&[0xDC4B, u16::from(b'a')]), vec![]);
            assert_eq!(runs(&units("\u{200D}👧")), vec![(0, 3)]);
        }
    }
}

/// The transcript in UI Automation, as a RichEdit window has it: a document whose text a screen reader can read and move through. A
/// windowless RichEdit makes that element itself (`IRicheditWindowlessAccessibility`); the host gives it a place (a site) under an element
/// of its own for the window, which UI Automation is given for it.
// (Windows's names for UI Automation's constants, which are matched on there)
#[allow(non_upper_case_globals)]
mod access {
    use std::ffi::c_void;

    use windows::core::{implement, Error, Interface, Result, GUID};
    use windows_core::IUnknownImpl;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Com::SAFEARRAY;
    use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayPutElement};
    use windows::Win32::System::Variant::{VARIANT, VT_I4};
    use windows::Win32::UI::Accessibility::*;

    use super::{slot, Host};

    const IID_WINDOWLESS_ACCESSIBILITY: GUID = GUID::from_u128(0x983e572d_20cd_460b_9104_83111592dd10);

    /// The window's element: a pane named for what it holds, whose one child is the text.
    #[implement(IRawElementProviderSimple, IRawElementProviderFragment, IRawElementProviderFragmentRoot)]
    struct Window {
        window: HWND,
        text: IRawElementProviderFragment,
    }

    /// Where the text's element stands: under the window's.
    #[implement(IRawElementProviderWindowlessSite)]
    struct Site {
        window: HWND,
    }

    fn handle(window: windows_sys::Win32::Foundation::HWND) -> HWND {
        HWND(window)
    }

    /// The window's element, made the first time it is asked for. None where the text services make none.
    pub unsafe fn root(host: &Host) -> Option<IRawElementProviderSimple> {
        if let Some(root) = host.access.borrow().as_ref() {
            return Some(root.clone());
        }
        let services = host.services.get();
        let table = *(services as *const *const usize);
        let query: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 = std::mem::transmute(*table);
        let mut maker: *mut c_void = std::ptr::null_mut();
        if query(services, &IID_WINDOWLESS_ACCESSIBILITY, &mut maker) < 0 || maker.is_null() {
            return None;
        }
        let maker_table = *(maker as *const *const usize);
        // CreateProvider(site, provider)
        let create: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32 = std::mem::transmute(*maker_table.add(3));
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*maker_table.add(slot::RELEASE));
        let site: IRawElementProviderWindowlessSite = Site { window: handle(host.window) }.into();
        let mut made: *mut c_void = std::ptr::null_mut();
        let said = create(maker, site.as_raw(), &mut made);
        release(maker);
        if said < 0 || made.is_null() {
            return None;
        }
        let text = IRawElementProviderSimple::from_raw(made);
        let text: IRawElementProviderFragment = text.cast().ok()?;
        let root: IRawElementProviderSimple = Window { window: handle(host.window), text }.into();
        *host.access.borrow_mut() = Some(root.clone());
        Some(root)
    }

    pub unsafe fn give(window: windows_sys::Win32::Foundation::HWND, wparam: windows_sys::Win32::Foundation::WPARAM, lparam: windows_sys::Win32::Foundation::LPARAM, root: &IRawElementProviderSimple) -> isize {
        let LRESULT(result) = UiaReturnRawElementProvider(handle(window), WPARAM(wparam), LPARAM(lparam), root);
        result
    }

    /// As the window goes: UI Automation lets go of its elements, and they of the text.
    pub unsafe fn let_go(host: &Host) {
        let root = host.access.borrow_mut().take();
        if let Some(root) = root {
            UiaReturnRawElementProvider(handle(host.window), WPARAM(0), LPARAM(0), None::<&IRawElementProviderSimple>);
            let _ = UiaDisconnectProvider(&root);
        }
    }

    /// The window's element as a fragment, from the host the window keeps: for the site, which holds only the window.
    unsafe fn window_element(window: HWND) -> Option<IRawElementProviderFragment> {
        let host = windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(window.0, 0) as *const Host;
        if host.is_null() {
            return None;
        }
        (*host).access.borrow().as_ref().and_then(|root| root.cast().ok())
    }

    impl IRawElementProviderSimple_Impl for Window_Impl {
        /// Called on the window's thread, as UI Automation does for one that does not say it keeps COM's rules: what it reads of the host
        /// (its name, its elements) is the window's, and not for another thread. (This object is agile, and with COM's rules it was called
        /// on the asking client's.)
        fn ProviderOptions(&self) -> Result<ProviderOptions> {
            Ok(ProviderOptions_ServerSideProvider)
        }

        fn GetPatternProvider(&self, _pattern: UIA_PATTERN_ID) -> Result<windows::core::IUnknown> {
            Err(Error::empty())
        }

        /// Its name, where the window's own would be all of its text.
        fn GetPropertyValue(&self, property: UIA_PROPERTY_ID) -> Result<VARIANT> {
            Ok(match property {
                UIA_NamePropertyId => {
                    let host = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(self.window.0, 0) } as *const Host;
                    let name = if host.is_null() { "Conversation" } else { unsafe { (*host).name.get() } };
                    VARIANT::from(crate::lang::t(name))
                }
                UIA_ControlTypePropertyId => VARIANT::from(UIA_PaneControlTypeId.0),
                _ => VARIANT::default(),
            })
        }

        fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
            unsafe { UiaHostProviderFromHwnd(self.window) }
        }
    }

    impl IRawElementProviderFragment_Impl for Window_Impl {
        fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
            match direction {
                NavigateDirection_FirstChild | NavigateDirection_LastChild => Ok(self.text.clone()),
                _ => Err(Error::empty()),
            }
        }

        /// None: a window's element has the window's.
        fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
            Ok(std::ptr::null_mut())
        }

        fn BoundingRectangle(&self) -> Result<UiaRect> {
            let mut area = windows::Win32::Foundation::RECT::default();
            unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect(self.window.0, std::ptr::addr_of_mut!(area).cast()) };
            Ok(UiaRect { left: area.left.into(), top: area.top.into(), width: (area.right - area.left).into(), height: (area.bottom - area.top).into() })
        }

        fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
            Ok(std::ptr::null_mut())
        }

        fn SetFocus(&self) -> Result<()> {
            unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(self.window.0) };
            Ok(())
        }

        fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
            Ok(self.to_interface())
        }
    }

    impl IRawElementProviderFragmentRoot_Impl for Window_Impl {
        fn ElementProviderFromPoint(&self, _x: f64, _y: f64) -> Result<IRawElementProviderFragment> {
            Ok(self.text.clone())
        }

        fn GetFocus(&self) -> Result<IRawElementProviderFragment> {
            Ok(self.text.clone())
        }
    }

    impl IRawElementProviderWindowlessSite_Impl for Site_Impl {
        fn GetAdjacentFragment(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
            match direction {
                NavigateDirection_Parent => unsafe { window_element(self.window) }.ok_or_else(Error::empty),
                _ => Err(Error::empty()),
            }
        }

        /// What the text's own ids are put after: the window's element's, which UI Automation fills in.
        fn GetRuntimeIdPrefix(&self) -> Result<*mut SAFEARRAY> {
            unsafe {
                let array = SafeArrayCreateVector(VT_I4, 0, 2);
                if array.is_null() {
                    return Err(Error::from_hresult(windows::Win32::Foundation::E_OUTOFMEMORY));
                }
                for (index, value) in [UiaAppendRuntimeId as i32, 1].iter().enumerate() {
                    SafeArrayPutElement(array, &(index as i32), (value as *const i32).cast())?;
                }
                Ok(array)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The face of each character of a window of the class, by position.
    unsafe fn faces(window: HWND, length: i32) -> Vec<String> {
        (0..length)
            .map(|at| {
                let range = [at, at + 1];
                SendMessageW(window, WM_USER + 55, 0, range.as_ptr() as LPARAM); // EM_EXSETSEL
                let mut format = [0u8; 116];
                format[..4].copy_from_slice(&116u32.to_le_bytes());
                SendMessageW(window, WM_USER + 58, 1, format.as_mut_ptr() as LPARAM); // EM_GETCHARFORMAT, SCF_SELECTION
                let face: Vec<u16> = format[26..90].chunks(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).take_while(|unit| *unit != 0).collect();
                String::from_utf16_lossy(&face)
            })
            .collect()
    }

    /// Emoji written after paragraphs, in pieces as an answer comes, are in an emoji face, and the words beside them are not: the places
    /// read back are the places the face is set at.
    /// An update is drawn in its own rectangles where they are few and leave much of the one around them out, and as that one otherwise.
    #[test]
    fn an_update_is_drawn_in_parts_only_where_that_saves_drawing() {
        let rect = |left, top, right, bottom| RECT { left, top, right, bottom };
        let around = rect(0, 0, 2800, 1600);
        // (a frame that follows an answer: the fade at the top, and at the foot the fade and the strip the text left)
        let bands = [rect(0, 0, 2800, 60), rect(0, 1530, 2800, 1600)];
        let drawn = parts_to_draw(&bands, around);
        assert!(drawn.len() == 2 && drawn[0].bottom == 60 && drawn[1].top == 1530);
        let drawn = parts_to_draw(&bands[..1], bands[0]);
        assert!(drawn.len() == 1 && drawn[0].bottom == 60);
        // (most of it, or many pieces: the one around them)
        let most = [rect(0, 0, 2800, 700), rect(0, 800, 2800, 1600)];
        let drawn = parts_to_draw(&most, around);
        assert!(drawn.len() == 1 && drawn[0].top == 0 && drawn[0].bottom == 1600);
        let many: Vec<RECT> = (0..20).map(|at| rect(0, at * 80, 10, at * 80 + 2)).collect();
        assert_eq!(parts_to_draw(&many, around).len(), 1);
    }

    /// What a copy of a card with what is before and after it puts in the composer: its words, and no table with its lines. (The data goes from one to the other as a copy and a paste hand it
    /// over, `IRichEditOle::GetClipboardData` and `ImportDataObject`: the clipboard is the person's.)
    #[test]
    fn a_card_copied_with_what_is_around_it_goes_into_a_plain_text_as_its_words() {
        unsafe {
            register(windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()));
            let (class, title) = (crate::paint::wide(CLASS), crate::paint::wide(""));
            let make = |style: u32| CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_POPUP | ES_MULTILINE | style, 0, 0, 600, 300, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            let (from, plain, rich) = (make(ES_READONLY), make(0), make(0));
            assert_eq!(SendMessageW(plain, EM_SETTEXTMODE, TM_PLAINTEXT, 0), 0);
            // (what the theme and the size of the window do to a control: each has the text services asked for their properties again)
            for window in [plain, rich] {
                SendMessageW(window, WM_STYLECHANGED, 0, 0);
            }
            assert_eq!(SendMessageW(plain, WM_USER + 90, 0, 0) & 3, 1, "it is a plain text still");
            let end = || SendMessageW(from, WM_USER + 177, usize::MAX, -1);
            let write = |words: &str| {
                end();
                let words = crate::paint::wide(words);
                SendMessageW(from, 0xC2, 0, words.as_ptr() as LPARAM);
            };
            write("before\r");
            let row = crate::rtf::row(&crate::rtf::Row { lines: &["what I said", "in two lines"], face: "Segoe UI", points: 11, color: 0, back: 0xEEEEEE, width: 3000, right: true, column: 8000, padding: (120, 60) });
            let row: Vec<u8> = row.into_bytes().into_iter().chain(std::iter::once(0)).collect();
            end();
            SendMessageW(from, WM_USER + 97, [2u32, 65001].as_ptr() as WPARAM, row.as_ptr() as LPARAM);
            write("after");
            let slot_of = |object: *mut c_void, index: usize| *(*(object as *const *const usize)).add(index);
            let ole = |window: HWND| {
                let mut ole: *mut c_void = std::ptr::null_mut();
                SendMessageW(window, WM_USER + 60, 0, std::ptr::addr_of_mut!(ole) as LPARAM);
                ole
            };
            let whole = [0i32, 1000];
            let mut data: *mut c_void = std::ptr::null_mut();
            let get: unsafe extern "system" fn(*mut c_void, *const i32, u32, *mut *mut c_void) -> i32 = std::mem::transmute(slot_of(ole(from), 17));
            assert!(get(ole(from), whole.as_ptr(), 1, &mut data) >= 0 && !data.is_null());
            let pasted = |window: HWND| {
                let put: unsafe extern "system" fn(*mut c_void, *mut c_void, u16, *mut c_void) -> i32 = std::mem::transmute(slot_of(ole(window), 18));
                assert!(put(ole(window), data, 0, std::ptr::null_mut()) >= 0);
                // (as RTF, which says whether there is a table in it)
                unsafe extern "system" fn take(cookie: usize, bytes: *mut u8, count: i32, done: *mut i32) -> u32 {
                    (*(cookie as *mut Vec<u8>)).extend_from_slice(std::slice::from_raw_parts(bytes, count as usize));
                    *done = count;
                    0
                }
                #[repr(C, packed(4))]
                struct Stream { cookie: usize, error: u32, take: unsafe extern "system" fn(usize, *mut u8, i32, *mut i32) -> u32 }
                let out = |format: usize| {
                    let mut bytes: Vec<u8> = Vec::new();
                    let mut stream = Stream { cookie: std::ptr::addr_of_mut!(bytes) as usize, error: 0, take };
                    SendMessageW(window, WM_USER + 74, format, std::ptr::addr_of_mut!(stream) as LPARAM);
                    bytes
                };
                (String::from_utf8_lossy(&out(2)).into_owned(), String::from_utf8_lossy(&out(1)).into_owned())
            };
            let (as_rtf, _) = pasted(rich);
            assert!(as_rtf.contains("\\trowd"), "a rich text takes the table: what this is about");
            let (as_rtf, words) = pasted(plain);
            assert!(!as_rtf.contains("\\trowd"), "{as_rtf}");
            assert_eq!(words.split(['\r', '\n']).filter(|line| !line.is_empty()).collect::<Vec<_>>(), ["before", "what I said", "in two lines", "after"], "{words:?}");
            for window in [from, plain, rich] {
                DestroyWindow(window);
            }
        }
    }

    #[test]
    fn what_waits_to_be_drawn_still_does_after_the_window_drew_nothing_for_a_while() {
        use windows_sys::Win32::Graphics::Gdi::{GetUpdateRect, ValidateRect};
        unsafe {
            register(windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()));
            let (class, title) = (crate::paint::wide(CLASS), crate::paint::wide(""));
            // (visible, as only such a window has anything to draw: off every screen, and never given the focus)
            let (tool, no_activate, shown) = (0x80, 0x0800_0000, 0x1000_0000);
            let window = CreateWindowExW(tool | no_activate, class.as_ptr(), title.as_ptr(), WS_POPUP | shown | ES_MULTILINE | ES_READONLY, -20000, 0, 400, 300, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            let waiting = || {
                let mut area = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                GetUpdateRect(window, &mut area, 0);
                (area.left, area.top, area.right, area.bottom)
            };
            ValidateRect(window, std::ptr::null());
            assert_eq!(waiting(), (0, 0, 0, 0));
            let asked = RECT { left: 10, top: 20, right: 300, bottom: 200 };
            InvalidateRect(window, &asked, 0);
            assert_eq!(waiting(), (10, 20, 300, 200));
            // As the end of a conversation is written: what the services ask for meanwhile is let go, and what waited before is not.
            set_missed(window, None);
            SendMessageW(window, WM_SETREDRAW, 0, 0);
            let before = missed(window);
            host_of(window).unwrap().missing(RECT { left: 0, top: 0, right: 400, bottom: 300 });
            set_missed(window, before);
            SendMessageW(window, WM_SETREDRAW, 1, 0);
            assert_eq!(waiting(), (10, 20, 300, 200));
            DestroyWindow(window);
        }
    }

    #[test]
    fn the_pointer_stays_shown_while_a_text_is_typed_in() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursor, LoadCursorW, IDC_ARROW};
        unsafe {
            register(windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()));
            let (class, title) = (crate::paint::wide(CLASS), crate::paint::wide(""));
            let window = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_POPUP | ES_MULTILINE, 0, 0, 400, 300, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            let arrow = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
            // (this thread's own cursor: it is on no window of it, and the person's pointer is not touched)
            SetCursor(arrow);
            SendMessageW(window, 0x102, 'a' as usize, 1); // WM_CHAR
            assert_eq!(SendMessageW(window, 0x0E, 0, 0), 1, "typed"); // WM_GETTEXTLENGTH
            assert_eq!(GetCursor(), arrow);
            DestroyWindow(window);
        }
    }

    #[test]
    fn a_view_made_taller_or_lower_has_its_text_where_a_whole_layout_would() {
        unsafe {
            register(windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()));
            let (class, title) = (crate::paint::wide(CLASS), crate::paint::wide(""));
            let window = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_POPUP | ES_MULTILINE | ES_READONLY | WS_VSCROLL, 0, 0, 700, 600, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            let words = crate::paint::wide(&"a line of the text that is wrapped where its column ends, 折り返される行 \r".repeat(200));
            SendMessageW(window, 0xC2, 0, words.as_ptr() as LPARAM);
            let host = host_of(window).unwrap();
            let scroll_to = |y: i32| SendMessageW(window, WM_USER + 222, 0, [0i32, y].as_ptr() as LPARAM); // EM_SETSCROLLPOS
            let places = || {
                let mut places = vec![];
                for at in [0isize, 500, 3000, 9000] {
                    let mut place = [0i32; 2];
                    SendMessageW(window, WM_USER + 38, place.as_mut_ptr() as WPARAM, at); // EM_POSFROMCHAR
                    places.push(place);
                }
                let call: unsafe extern "system" fn(*mut c_void, *mut i32, *mut i32, *mut i32, *mut i32, *mut i32) -> i32 = host.slot(slot::GET_VSCROLL);
                let mut bar = [0i32; 5];
                call(host.services.get(), &mut bar[0], &mut bar[1], &mut bar[2], &mut bar[3], &mut bar[4]);
                (places, bar)
            };
            let set = |right: i32, bottom: i32| {
                let area = RECT { left: 20, top: 0, right, bottom };
                SendMessageW(window, EM_SETRECT, 0, std::ptr::addr_of!(area) as LPARAM)
            };
            set(500, 600);
            // (the width too, the last time: laid out anew, by the same way as ever)
            for (right, bottom) in [(500, 400), (500, 560), (500, 120), (400, 300)] {
                set(right, bottom);
                scroll_to(1500);
                let given = places();
                assert_eq!(given.1[3], bottom, "the page is as tall as the view");
                host.lay_out();
                scroll_to(1500);
                assert_eq!(given, places(), "{right} {bottom}");
            }
            DestroyWindow(window);
        }
    }

    #[test]
    fn the_scroll_bar_has_the_page_of_a_view_made_taller_or_lower() {
        unsafe {
            register(windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()));
            let (class, title) = (crate::paint::wide(CLASS), crate::paint::wide(""));
            // (as the conversation has it: its bar is disabled where all of the text is in view, and not hidden)
            let window = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_POPUP | ES_MULTILINE | ES_READONLY | ES_DISABLENOSCROLL | WS_VSCROLL, 0, 0, 700, 600, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            let page_at = |height: i32| {
                let area = RECT { left: 20, top: 0, right: 500, bottom: height };
                SendMessageW(window, EM_SETRECT, 0, std::ptr::addr_of!(area) as LPARAM);
                let mut bar: SCROLLINFO = std::mem::zeroed();
                bar.cbSize = std::mem::size_of::<SCROLLINFO>() as u32;
                bar.fMask = SIF_ALL;
                GetScrollInfo(window, SB_VERT, &mut bar);
                bar.nPage as i32
            };
            let disabled = || {
                let mut state: windows_sys::Win32::UI::WindowsAndMessaging::SCROLLBARINFO = std::mem::zeroed();
                state.cbSize = std::mem::size_of_val(&state) as u32;
                GetScrollBarInfo(window, -5, &mut state) != 0 && state.rgstate[0] & 1 != 0 // OBJID_VSCROLL, STATE_SYSTEM_UNAVAILABLE
            };
            page_at(600);
            let words = crate::paint::wide(&"a line of the text that is wrapped where its column ends, 折り返される行 \r".repeat(200));
            SendMessageW(window, 0xC2, 0, words.as_ptr() as LPARAM);
            for height in [600, 502, 560, 120, 300] {
                assert_eq!(page_at(height), height);
                assert!(!disabled(), "{height}");
            }
            // A text that is all in view leaves the range of the one before it: its bar stays disabled at any height that shows all of it.
            SendMessageW(window, 0x0C, 0, crate::paint::wide("one line").as_ptr() as LPARAM); // WM_SETTEXT
            assert!(disabled());
            for height in [400, 200, 600] {
                page_at(height);
                assert!(disabled(), "{height}");
            }
            DestroyWindow(window);
        }
    }

    #[test]
    fn growing_a_scrolled_composer_pulls_earlier_lines_back_into_view() {
        unsafe {
            register(windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()));
            let (class, title) = (crate::paint::wide(CLASS), crate::paint::wide(""));
            let window = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_POPUP | ES_MULTILINE | ES_AUTOVSCROLL | WS_VSCROLL, 0, 0, 600, 32, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            let set_height = |height: i32| {
                let area = RECT { left: 0, top: 0, right: 560, bottom: height };
                SendMessageW(window, EM_SETRECT, 0, std::ptr::addr_of!(area) as LPARAM);
            };
            let scroll_y = || {
                let mut pos = POINT { x: 0, y: 0 };
                SendMessageW(window, WM_USER + 221, 0, std::ptr::addr_of_mut!(pos) as LPARAM); // EM_GETSCROLLPOS
                pos.y
            };
            set_height(32);
            let pasted = crate::paint::wide("line 1\r\nline 2\r\nline 3\r\nline 4\r\nline 5\r\nline 6\r\nline 7\r\nline 8\r\nlast line");
            SendMessageW(window, 0xC2, 0, pasted.as_ptr() as LPARAM); // EM_REPLACESEL
            // Simulate the 1-line box scrolled down to its last line (as RichEdit does on paste in a focused composer).
            let mut bottom = POINT { x: 0, y: 10_000 };
            SendMessageW(window, WM_USER + 222, 0, std::ptr::addr_of_mut!(bottom) as LPARAM); // EM_SETSCROLLPOS
            let scrolled_at_one_line = scroll_y();
            assert!(scrolled_at_one_line > 0, "1-line box must be scrolled down to the last line");

            // Expanding to a taller-but-still-scrolling height pulls earlier lines back down into view.
            set_height(80);
            let scrolled_at_mid = scroll_y();
            assert!(scrolled_at_mid < scrolled_at_one_line, "growing box from 32 to 80 must reduce scroll_y ({scrolled_at_mid} < {scrolled_at_one_line})");

            // Expanding enough to hold all lines pulls scroll_y all the way back to 0.
            set_height(400);
            assert_eq!(scroll_y(), 0, "expanding to fit all lines must scroll back to top");
            DestroyWindow(window);
        }
    }

    #[test]
    fn emoji_get_their_face_and_their_neighbours_do_not() {
        unsafe {
            register(windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()));
            let (class, title) = (crate::paint::wide(CLASS), crate::paint::wide(""));
            let window = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_POPUP | ES_MULTILINE | ES_READONLY, 0, 0, 400, 300, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            assert!(!window.is_null());
            for piece in ["一行目です。\r", "二行目\r", "三行目 👋 に", "ほんご ✨\r", "四 🐶🎉 end"] {
                SendMessageW(window, WM_USER + 177, usize::MAX, -1); // EM_SETSEL to the end
                let text = crate::paint::wide(piece);
                SendMessageW(window, 0xC2, 0, text.as_ptr() as LPARAM); // EM_REPLACESEL
            }
            let written: Vec<u16> = "一行目です。\r二行目\r三行目 👋 にほんご ✨\r四 🐶🎉 end".encode_utf16().collect();
            let faces = faces(window, written.len() as i32);
            let emoji = emoji::runs(&written);
            let wrong: Vec<String> = faces
                .iter()
                .enumerate()
                // (an emoji RichEdit sets in Segoe UI Symbol again, as it does some of the Basic Multilingual Plane's, takes its colours where it is drawn)
                .filter(|(at, face)| if emoji.iter().any(|(start, end)| (*start..*end).contains(at)) { !matches!(face.as_str(), "Segoe UI Emoji" | "Segoe UI Symbol") } else { face.as_str() == "Segoe UI Emoji" })
                .map(|(at, face)| format!("{at} {:?} {face}", char::decode_utf16([written[at]]).next()))
                .collect();
            assert!(wrong.is_empty(), "in the wrong face: {wrong:?}\nall: {faces:?}");
            DestroyWindow(window);
        }
    }

    /// A TrueType font under another family name, for a face no Windows has: each `from` in its names becomes `to`, of as many letters,
    /// and the sums over them are made again.
    fn renamed(font: &[u8], from: &str, to: &str) -> Vec<u8> {
        fn sum(bytes: &[u8]) -> u32 {
            bytes.chunks(4).map(|four| {
                let mut word = [0u8; 4];
                word[..four.len()].copy_from_slice(four);
                u32::from_be_bytes(word)
            }).fold(0, u32::wrapping_add)
        }
        fn swap(bytes: &mut [u8], from: &[u8], to: &[u8]) {
            let mut at = 0;
            while at + from.len() <= bytes.len() {
                if &bytes[at..at + from.len()] == from {
                    bytes[at..at + from.len()].copy_from_slice(to);
                    at += from.len();
                } else {
                    at += 1;
                }
            }
        }
        assert_eq!(from.len(), to.len());
        let mut font = font.to_vec();
        let word = |font: &[u8], at: usize| u32::from_be_bytes(font[at..at + 4].try_into().unwrap()) as usize;
        let count = u16::from_be_bytes([font[4], font[5]]) as usize;
        let table = |font: &[u8], tag: &[u8]| (0..count).map(|at| 12 + 16 * at).find(|record| &font[*record..*record + 4] == tag).map(|record| (record, word(font, record + 8), word(font, record + 12))).unwrap();
        let utf16 = |text: &str| text.encode_utf16().flat_map(u16::to_be_bytes).collect::<Vec<u8>>();
        let (record, offset, length) = table(&font, b"name");
        swap(&mut font[offset..offset + length], &utf16(from), &utf16(to));
        swap(&mut font[offset..offset + length], from.as_bytes(), to.as_bytes());
        let names = sum(&font[offset..offset + length]);
        font[record + 4..record + 8].copy_from_slice(&names.to_be_bytes());
        let (record, head, length) = table(&font, b"head");
        font[head + 8..head + 12].fill(0);
        let heads = sum(&font[head..head + length]);
        font[record + 4..record + 8].copy_from_slice(&heads.to_be_bytes());
        let whole = 0xB1B0_AFBAu32.wrapping_sub(sum(&font));
        font[head + 8..head + 12].copy_from_slice(&whole.to_be_bytes());
        font
    }

    /// A face in no Windows font folder, only in a file beside the app, is the one the text services draw in: nothing is installed. The
    /// face is the shipped one under a name no Windows has. In a process of its own, as the text services keep the collection they were
    /// first given, and other tests here may have made some before.
    #[test]
    fn a_face_only_in_a_file_beside_the_app_is_drawn_in() {
        const NAME: &str = "textview::tests::a_face_only_in_a_file_beside_the_app_is_drawn_in";
        let Some(file) = std::env::var_os("DOGMIND_TEST_LENT_FACE") else {
            let regular = crate::paint::BUNDLED_FILES[0];
            let Some(folder) = crate::paint::font_folders().into_iter().find(|folder| folder.join(regular).is_file()) else { return };
            let dir = crate::in_container::tempdir().unwrap();
            let copy = dir.path().join("QZXUDGothic-Regular.ttf");
            std::fs::write(&copy, renamed(&std::fs::read(folder.join(regular)).unwrap(), "BIZ", "QZX")).unwrap();
            let run = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", NAME, "--nocapture", "--test-threads=1"]).env("DOGMIND_TEST_LENT_FACE", &copy).output().unwrap();
            let said = String::from_utf8_lossy(&run.stdout).into_owned() + &String::from_utf8_lossy(&run.stderr);
            assert!(run.status.success() && said.contains("1 passed"), "{said}");
            return;
        };
        let file = std::path::PathBuf::from(file);
        unsafe {
            assert!(lent::lend(std::slice::from_ref(&file), "QZX UDGothic"), "no Windows has this face, so it is lent");
            // (as the app has it: in GDI too, for this process alone)
            windows_sys::Win32::Graphics::Gdi::AddFontResourceExW(crate::paint::wide(&file.to_string_lossy()).as_ptr(), 0x10, std::ptr::null());
            register(windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null()));
            let (class, title) = (crate::paint::wide(CLASS), crate::paint::wide(""));
            let window = CreateWindowExW(0, class.as_ptr(), title.as_ptr(), WS_POPUP | ES_MULTILINE | ES_READONLY, 0, 0, 400, 300, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            assert!(!window.is_null());
            let text = crate::paint::wide("あいうえお abc 漢字");
            SendMessageW(window, WM_SETTEXT, 0, text.as_ptr() as LPARAM);
            let mut format = [0u8; 116];
            format[..4].copy_from_slice(&116u32.to_le_bytes());
            format[4..8].copy_from_slice(&0x2000_0000u32.to_le_bytes()); // CFM_FACE
            for (at, unit) in "QZX UDGothic".encode_utf16().enumerate() {
                format[26 + 2 * at..28 + 2 * at].copy_from_slice(&unit.to_le_bytes());
            }
            SendMessageW(window, WM_USER + 68, 4, format.as_mut_ptr() as LPARAM); // EM_SETCHARFORMAT, SCF_ALL
            use windows_sys::Win32::Graphics::Gdi::{CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject};
            let screen = GetDC(std::ptr::null_mut());
            let (device, bitmap) = (CreateCompatibleDC(screen), CreateCompatibleBitmap(screen, 400, 300));
            let was = SelectObject(device, bitmap);
            SendMessageW(window, WM_PRINTCLIENT, device as WPARAM, 0);
            SelectObject(device, was);
            DeleteObject(bitmap);
            DeleteDC(device);
            ReleaseDC(std::ptr::null_mut(), screen);
            DestroyWindow(window);
            let drawn = color::DRAWN_IN.with(|drawn| drawn.borrow().clone());
            assert!(!drawn.is_empty() && drawn.iter().all(|face| face == "QZX UDGothic"), "drawn in {drawn:?}");
        }
    }
}
