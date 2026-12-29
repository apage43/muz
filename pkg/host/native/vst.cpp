#include "vst_abi.hpp"
#include <dlfcn.h>
#include <array>

namespace {
using namespace abi;
struct Timer { Millis period; Steady::time_point next; };
class VstHost final : public Plugin, public IHostApplication, public IComponentHandler,
                      public IComponentHandler2, public IPlugFrame, public Linux::IRunLoop {
    bool (*exit_module)() = nullptr;
    IPluginFactory *factory = nullptr;
    IPluginFactory3 *factory3 = nullptr;
    IComponent *component = nullptr;
    IAudioProcessor *audio = nullptr;
    IEditController *control = nullptr;
    IConnectionPoint *left = nullptr, *right = nullptr;
    IMidiMapping *mapping = nullptr;
    IPlugView *view = nullptr;
    bool initialized = false, separate = false, attached = false, processing = false;
    std::unordered_map<string, std::array<char, 16>> classes;
    std::unordered_map<Linux::ITimerHandler *, Timer> timers;
    std::unordered_map<Linux::IEventHandler *, int> descriptors;
    std::vector<AudioBusBuffers> in, out;
    Changes changes, returned;
    EventList input, output;
    std::atomic<bool> rescan{false};
    int64_t steady = 0;

    tresult queryInterface(const TUID id, void **p) override {
        if (same(id, FUnknown_iid) || same(id, IHostApplication_iid)) *p = static_cast<IHostApplication *>(this);
        else if (same(id, IComponentHandler_iid)) *p = static_cast<IComponentHandler *>(this);
        else if (same(id, IComponentHandler2_iid)) *p = static_cast<IComponentHandler2 *>(this);
        else if (same(id, IPlugFrame_iid)) *p = static_cast<IPlugFrame *>(this);
        else if (same(id, Linux::IRunLoop_iid)) *p = static_cast<Linux::IRunLoop *>(this);
        else { *p = nullptr; return kNoInterface; }
        addRef(); return kResultOk;
    }
    uint32 addRef() override { return 1; }
    uint32 release() override { return 1; }
    tresult getName(String128 name) override { std::copy_n(u"BMZ", 4, name); return kResultOk; }
    tresult createInstance(TUID cid, TUID iid, void **obj) override {
        if (same(cid, IMessage_iid) && same(iid, IMessage_iid)) *obj = static_cast<IMessage *>(new Message);
        else if (same(cid, IAttributeList_iid) && same(iid, IAttributeList_iid)) *obj = static_cast<IAttributeList *>(new Attributes);
        else { *obj = nullptr; return kNoInterface; }
        return kResultOk;
    }
    tresult beginEdit(ParamID) override { return kResultOk; }
    tresult performEdit(ParamID id, ParamValue value) override {
        if (!std::isfinite(value) || !changes.add(id, 0, unit(value))) return kResultFalse;
        edited();
        return kResultOk;
    }
    tresult endEdit(ParamID) override { return kResultOk; }
    tresult restartComponent(int32 flags) override {
        if (flags & (kReloadComponent | kIoChanged | kLatencyChanged)) restart_requested = true;
        if (visible && (flags & kParamValuesChanged)) edited();
        rescan = true;
        return kResultOk;
    }
    tresult setDirty(TBool changed) override { if (changed) edited(); return kResultOk; }
    tresult requestOpenEditor(FIDString) override { return kResultFalse; }
    tresult startGroupEdit() override { return kResultOk; }
    tresult finishGroupEdit() override { return kResultOk; }
    tresult resizeView(IPlugView *sender, ViewRect *rect) override {
        if (!rect || sender != view || !window.resize(rect->getWidth(), rect->getHeight())) return kResultFalse;
        return view->onSize(rect);
    }
    tresult registerEventHandler(Linux::IEventHandler *handler, int fd) override {
        if (!handler || fd < 0 || fd == CONTROL_FD || !descriptors.emplace(handler, fd).second) return kInvalidArgument;
        handler->addRef(); return kResultOk;
    }
    tresult unregisterEventHandler(Linux::IEventHandler *handler) override {
        if (!descriptors.erase(handler)) return kResultFalse;
        handler->release(); return kResultOk;
    }
    tresult registerTimer(Linux::ITimerHandler *handler, Linux::TimerInterval ms) override {
        if (!handler || !ms || ms > UINT32_MAX || !timers.emplace(handler, Timer{Millis(ms), Steady::now() + Millis(ms)}).second)
            return kInvalidArgument;
        handler->addRef(); return kResultOk;
    }
    tresult unregisterTimer(Linux::ITimerHandler *handler) override {
        if (!timers.erase(handler)) return kResultFalse;
        handler->release(); return kResultOk;
    }
    void buses(BusDirection direction, std::vector<Bus> &buses, std::vector<AudioBusBuffers> &buffers) {
        int count = component->getBusCount(kAudio, direction);
        require(count >= 0 && count <= 64, "Invalid VST3 bus count");
        buses.clear(); buffers.clear();
        for (int i = 0; i < count; ++i) {
            BusInfo bus{};
            require(component->getBusInfo(kAudio, direction, i, bus) == kResultOk, "Cannot inspect VST3 audio bus");
            require(!(bus.flags & BusInfo::kIsControlVoltage), "VST3 control-voltage buses are not audio");
            require(component->activateBus(kAudio, direction, i, true) == kResultOk, "VST3 bus activation failed");
            buses.emplace_back(utf8(bus.name), bus.busType == kMain, bus.channelCount);
            auto &b = buffers.emplace_back();
            b.numChannels = bus.channelCount;
            b.channelBuffers32 = buses.back().channel.data();
        }
    }
    bool translate(const EventData &e, const ClockData &clock) {
        if (e.kind == Parameter) {
            auto *p = find(e.id);
            return p && p->automatable && p->writable && e.note < 0 && changes.add(p->id, e.offset, unit(e.value));
        }
        if (e.kind == CC || e.kind == Bend) {
            ParamID id = UINT32_MAX;
            if (e.kind == CC && e.id >= 128) return false;
            // Like mz, an unmapped controller has no parameter destination.
            // Only a failed enqueue of a mapped change is a lost event.
            if (!mapping ||
                mapping->getMidiControllerAssignment(0, e.channel, e.kind == CC ? CtrlNumber(e.id) : CtrlNumber(kPitchBend), id) != kResultOk ||
                id == UINT32_MAX)
                return true;
            return changes.add(id, e.offset, unit(e.value / (e.kind == CC ? 127. : 16383.)));
        }
        if (!note_input) return false;
        Event event{};
        event.sampleOffset = e.offset;
        event.ppqPosition = clock.beat + e.offset * clock.bpm / (60. * rate);
        auto ch = int16(e.channel), key = int16(e.key);
        auto id = int32(e.note);
        if (e.kind == On) {
            event.type = Event::kNoteOnEvent;
            event.noteOn = {ch, key, 0, std::max(1.f / 127, float(unit(e.value))), 0, id};
        } else if (e.kind == Off) {
            event.type = Event::kNoteOffEvent;
            event.noteOff = {ch, key, float(unit(e.value)), id, 0};
        } else if (e.kind == Pressure) {
            // The score's note-expression lane has no VST3 pressure type.
            // Polyphonic key pressure is a distinct MIDI gesture.
            return true;
        } else if (e.kind == Tune && e.id == 1) {
            if (input.events.empty()) return false;
            auto &on = input.events.back();
            if (on.type != Event::kNoteOnEvent || on.sampleOffset != event.sampleOffset ||
                on.noteOn.noteId != id || on.noteOn.channel != ch || on.noteOn.pitch != key) return false;
            on.noteOn.tuning = float(e.value) * 100.f;
            return true;
        } else if (e.kind >= Tune && e.kind <= Brightness && id >= 0) {
            constexpr uint32 types[] = {kTuningTypeID, kVolumeTypeID, kPanTypeID, kVibratoTypeID, kExpressionTypeID, kBrightnessTypeID};
            auto type = types[e.kind - Tune];
            // mz sends standard VST3 types even when the optional
            // INoteExpressionController listing is absent or incomplete.
            double value = e.kind == Tune ? .5 + e.value / 240 : e.kind == Volume ? e.value / 4 : e.value;
            event.type = Event::kNoteExpressionValueEvent;
            event.noteExpressionValue = {type, id, unit(value)};
        } else return false;
        return input.addEvent(event) == kResultOk;
    }
    void flush() {
        if (!changes.getParameterCount()) return;
        bool was_active = active;
        if (!active) activate();
        process({0, 0, 120, 0, 4, 4, 0, 0}, {}, 0);
        if (!was_active) stop();
    }
public:
    void init(void *handle) {
        auto enter = reinterpret_cast<bool (*)(void *)>(dlsym(handle, "ModuleEntry"));
        require(!enter || enter(handle), "Cannot initialize VST3 module");
        exit_module = reinterpret_cast<bool (*)()>(dlsym(handle, "ModuleExit"));
        auto get = reinterpret_cast<IPluginFactory *(*)()>(dlsym(handle, "GetPluginFactory"));
        require(get && (factory = get()), "Missing VST3 factory");
        factory3 = query<IPluginFactory3>(factory, IPluginFactory3_iid);
        if (factory3) factory3->setHostContext(static_cast<IHostApplication *>(this));
    }
    ~VstHost() override {
        hide(); stop();
        if (left && right) { left->disconnect(right); right->disconnect(left); }
        drop(left); drop(right); drop(mapping);
        if (control) {
            control->setComponentHandler(nullptr);
            if (separate) control->terminate();
            drop(control);
        }
        drop(audio);
        if (initialized) component->terminate();
        drop(component);
        if (factory3) factory3->setHostContext(nullptr);
        drop(factory3); drop(factory);
        for (auto &d : descriptors) d.first->release();
        for (auto &t : timers) t.first->release();
        if (exit_module) exit_module();
    }
    std::vector<Descriptor> scan() override {
        PFactoryInfo vendor{};
        factory->getFactoryInfo(&vendor);
        std::vector<Descriptor> result;
        int count = factory->countClasses();
        require(count >= 0 && count <= 4096, "Invalid VST3 class count");
        auto *v2 = query<IPluginFactory2>(factory, IPluginFactory2_iid);
        for (int i = 0; i < count; ++i) {
            PClassInfo info{};
            if (factory->getClassInfo(i, &info) != kResultOk || strcmp(info.category, kVstAudioEffectClass)) continue;
            Descriptor d{hex(info.cid), info.name, vendor.vendor, "", "vst3", false};
            PClassInfo2 detail{};
            if (v2 && v2->getClassInfo2(i, &detail) == kResultOk) {
                if (*detail.vendor) d.vendor = detail.vendor;
                d.version = detail.version;
                d.instrument = strstr(detail.subCategories, "Instrument") != nullptr;
            }
            memcpy(classes[d.id].data(), info.cid, 16);
            result.push_back(std::move(d));
        }
        drop(v2);
        return result;
    }
    void create() override {
        auto *context = static_cast<IHostApplication *>(this);
        void *obj = nullptr;
        require(factory->createInstance(classes.at(desc.id).data(), IComponent_iid, &obj) == kResultOk && obj,
                "Cannot create VST3 component");
        component = static_cast<IComponent *>(obj);
        component->setIoMode(offline ? kOfflineProcessing : kSimple);
        require(component->initialize(context) == kResultOk, "Cannot initialize VST3 component");
        initialized = true;
        audio = query<IAudioProcessor>(component, IAudioProcessor_iid);
        require(audio && audio->canProcessSampleSize(kSample32) == kResultOk, "VST3 processor requires unsupported sample format");
        control = query<IEditController>(component, IEditController_iid);
        TUID cid{};
        if (!control && component->getControllerClassId(cid) == kResultOk) {
            obj = nullptr;
            require(factory->createInstance(cid, IEditController_iid, &obj) == kResultOk && obj, "Cannot create VST3 controller");
            control = static_cast<IEditController *>(obj);
            require(control->initialize(context) == kResultOk, "Cannot initialize VST3 controller");
            separate = true;
        }
        if (!control) return;
        control->setComponentHandler(this);
        if (separate) {
            left = query<IConnectionPoint>(component, IConnectionPoint_iid);
            right = query<IConnectionPoint>(control, IConnectionPoint_iid);
            if (left && right) { left->connect(right); right->connect(left); }
            Stream initial;
            if (component->getState(&initial) == kResultOk && !initial.failed) {
                initial.pos = 0;
                control->setComponentState(&initial);
            }
        }
        mapping = query<IMidiMapping>(control, IMidiMapping_iid);
        midi = mapping != nullptr;
#ifdef BMZ_HOST_X11
        // Some controllers build an entire editor just to answer this
        // question. Keep the controller for state, MIDI and parameters.
        if (probe_editor) {
            auto *v = control->createView(ViewType::kEditor);
            editor = v && v->isPlatformTypeSupported(kPlatformTypeX11EmbedWindowID) == kResultOk;
            drop(v);
        }
#endif
    }
    void activate() override {
        buses(kInput, inputs, in); buses(kOutput, outputs, out);
        note_input = component->getBusCount(kEvent, kInput) > 0;
        if (note_input) require(component->activateBus(kEvent, kInput, 0, true) == kResultOk, "VST3 note bus activation failed");
        if (note_input && inputs.empty()) desc.instrument = true;
        ProcessSetup setup{offline ? kOffline : kRealtime, kSample32, MAX_FRAMES, rate};
        if (audio->setupProcessing(setup) != kResultOk) {
            setup.processMode = kRealtime;
            require(offline && audio->setupProcessing(setup) == kResultOk, "VST3 processing setup failed");
            offline = false;
        }
        require(component->setActive(true) == kResultOk, "VST3 activation failed");
        start_audio();
        update_timing();
    }
    void start_audio() {
        active = true;
        auto result = audio->setProcessing(true);
        require(result == kResultOk || result == kNotImplemented, "VST3 processing failed to start");
        processing = true;
    }
    void reset_audio() override {
        auto result = audio->setProcessing(false);
        require(result == kResultOk || result == kNotImplemented, "VST3 processing failed to stop");
        processing = false;
        steady = 0;
        start_audio();
    }
    void update_timing() override {
        latency = audio->getLatencySamples(); tail = audio->getTailSamples();
    }
    void stop() override {
        if (processing) audio->setProcessing(false);
        if (active) component->setActive(false);
        processing = active = false;
    }
    void refresh() override {
        params.clear();
        if (!control) return;
        ParamID wheel_id = UINT32_MAX;
        wheel = mapping && mapping->getMidiControllerAssignment(0, 0, kPitchBend, wheel_id) == kResultOk &&
                wheel_id != UINT32_MAX;
        note_expression = false;
        if (auto *expr = query<INoteExpressionController>(control, INoteExpressionController_iid)) {
            for (int ch = 0; ch < 16; ++ch) {
                int n = expr->getNoteExpressionCount(0, ch);
                require(n <= 4096, "Too many VST3 expression types");
                for (int i = 0; i < n; ++i) {
                    NoteExpressionTypeInfo info{};
                    if (expr->getNoteExpressionInfo(0, ch, i, info) == kResultOk && info.typeId <= kBrightnessTypeID)
                        note_expression = true;
                }
            }
            drop(expr);
        }
        std::unordered_map<UnitID, std::pair<UnitID, string>> units;
        if (auto *u = query<IUnitInfo>(control, IUnitInfo_iid)) {
            int count = u->getUnitCount();
            require(count <= 65536, "Too many VST3 units");
            for (int i = 0; i < count; ++i) {
                UnitInfo info{};
                if (u->getUnitInfo(i, info) == kResultOk) units[info.id] = {info.parentUnitId, utf8(info.name)};
            }
            drop(u);
        }
        int count = control->getParameterCount();
        require(count >= 0 && count <= 65536, "Invalid VST3 parameter count");
        for (int i = 0; i < count; ++i) {
            ParameterInfo p{};
            require(control->getParameterInfo(i, p) == kResultOk, "Cannot inspect VST3 parameter");
            string module;
            auto id = p.unitId;
            for (unsigned depth = 0; id != kNoParentUnitId && units.count(id); ++depth) {
                require(depth < 128, "Invalid VST3 unit tree");
                auto &u = units.at(id);
                if (!u.second.empty()) module = u.second + (module.empty() ? "" : "/" + module);
                id = u.first;
            }
            // Like mz's u16 device scale, count both endpoints as choices.
            auto steps = uint32_t(std::clamp<int32_t>(p.stepCount, 0, UINT16_MAX - 1));
            params.push_back({p.id, utf8(p.title), module, 0, 1, p.defaultNormalizedValue, control->getParamNormalized(p.id),
                steps != 0, !(p.flags & ParameterInfo::kIsReadOnly), bool(p.flags & ParameterInfo::kCanAutomate), false, nullptr, steps});
        }
        index();
    }
    void set(Param &p, double value) override {
        require(control->setParamNormalized(p.id, value) == kResultOk && changes.add(p.id, 0, value), "VST3 parameter rejected");
        flush();
    }
    void process(const ClockData &c, const Events &events, int frames) override {
        input.events.clear(); output.events.clear(); returned.clear();
        for (auto &e : events) if (!translate(e, c)) ++lost;
        ProcessContext ctx{};
        ctx.state = ProcessContext::kContTimeValid | ProcessContext::kProjectTimeMusicValid | ProcessContext::kBarPositionValid |
                    ProcessContext::kTimeSigValid | ProcessContext::kTempoValid | (c.playing ? ProcessContext::kPlaying : 0);
        ctx.sampleRate = rate; ctx.projectTimeSamples = c.frame; ctx.continousTimeSamples = steady;
        ctx.projectTimeMusic = c.beat; ctx.barPositionMusic = c.bar_start; ctx.tempo = c.bpm;
        ctx.timeSigNumerator = c.numerator; ctx.timeSigDenominator = c.denominator;
        for (auto &b : out) b.silenceFlags = 0;
        ProcessData block;
        block.processMode = offline ? kOffline : kRealtime;
        block.numSamples = frames;
        block.numInputs = in.size(); block.inputs = in.data();
        block.numOutputs = out.size(); block.outputs = out.data();
        block.inputEvents = &input; block.outputEvents = &output;
        block.inputParameterChanges = &changes; block.outputParameterChanges = &returned;
        block.processContext = &ctx;
        auto result = audio->process(block);
        changes.clear();
        require(result == kResultOk, "VST3 processor failed");
        steady += frames;
        lost += output.events.size();
        for (int i = 0; i < returned.getParameterCount(); ++i) {
            auto &q = returned.queues[i];
            if (control && !q.points.empty()) control->setParamNormalized(q.id, q.points.back().second);
        }
    }
    void load(const Bytes &data) override {
        changes.clear();
        size_t start = 0;
        uint32_t n = data.size();
        if (data.size() >= 4 && !memcmp(data.data(), "MZV3", 4)) {
            require(data.size() >= 8, "Truncated MZV3 state");
            memcpy(&n, data.data() + 4, 4); start = 8;
            require(n <= data.size() - start, "Invalid MZV3 component size");
        }
        Stream component_state(data.data() + start, n);
        require(component->setState(&component_state) == kResultOk, "VST3 component state rejected");
        if (control && separate) {
            component_state.pos = 0;
            auto result = control->setComponentState(&component_state);
            require(result == kResultOk || result == kNotImplemented, "VST3 controller rejected component state");
        }
        if (data.size() > start + n) {
            Stream own(data.data() + start + n, data.size() - start - n);
            require(control && control->setState(&own) == kResultOk, "VST3 controller state rejected");
        }
    }
    Bytes capture() override {
        flush();
        Stream main, controller;
        require(component->getState(&main) == kResultOk && !main.failed, "VST3 component capture failed");
        if (control && separate) {
            auto result = control->getState(&controller);
            require(!controller.failed && (result == kResultOk || (controller.bytes.empty() &&
                (result == kNotImplemented || result == kResultFalse))), "VST3 controller capture failed");
        }
        require(main.size + controller.size + 8 <= MAX_STATE, "VST3 state too large");
        Bytes result(8);
        result.reserve(8 + main.size + controller.size);
        memcpy(result.data(), "MZV3", 4);
        uint32_t n = main.size;
        memcpy(result.data() + 4, &n, 4);
        result.insert(result.end(), main.bytes.begin(), main.bytes.end());
        result.insert(result.end(), controller.bytes.begin(), controller.bytes.end());
        return result;
    }
    void show(uint64_t parent) override {
        require(editor && (view = control->createView(ViewType::kEditor)), "No X11 VST3 editor");
        ViewRect rect{};
        require(view->getSize(&rect) == kResultOk, "Cannot size VST3 editor");
        window.open(parent, desc.name, rect.getWidth(), rect.getHeight());
        view->setFrame(this);
        require(view->attached(reinterpret_cast<void *>(window.window), kPlatformTypeX11EmbedWindowID) == kResultOk,
                "Cannot attach VST3 editor");
        attached = visible = true;
    }
    void hide() override {
        if (view) {
            if (attached) view->removed();
            view->setFrame(nullptr);
            drop(view);
        }
        attached = visible = false;
        window.close();
    }
    void idle() override {
        if (rescan.exchange(false)) refresh();
        if (!timers.empty()) {
            auto now = Steady::now();
            std::vector<Linux::ITimerHandler *> due;
            for (auto &[handler, timer] : timers) if (timer.next <= now) {
                timer.next = now + timer.period;
                due.push_back(handler);
            }
            for (auto *h : due) if (timers.count(h)) h->onTimer();
        }
        if (!descriptors.empty()) {
            std::vector<std::pair<Linux::IEventHandler *, int>> ready;
            for (auto [handler, fd] : descriptors) {
                pollfd f{fd, POLLIN, 0};
                if (poll(&f, 1, 0) > 0 && (f.revents & POLLIN)) ready.emplace_back(handler, fd);
            }
            for (auto [h, fd] : ready) if (descriptors.count(h)) h->onFDIsSet(fd);
        }
        if (active && changes.getParameterCount()) flush();
    }
};
} // namespace

std::unique_ptr<Plugin> vst_plugin(void *handle) {
    auto p = std::make_unique<VstHost>();
    p->init(handle);
    return p;
}
