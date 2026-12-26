import { api } from '../api.js';
import { confirmDialog, escapeHtml, pageHeader, renderShell, setLoading, toast } from '../components.js';

function field(label, id, value, type = 'text', extra = '') { return `<label class="field"><span>${escapeHtml(label)}</span><input id="${id}" type="${type}" value="${escapeHtml(value ?? '')}" ${extra}></label>`; }

export async function renderSettings(ctx) {
  const settings = await api.get('/api/ui/settings');
  const llm = settings.llm || {};
  const autoCompleteEnabled = settings.auto_complete_enabled !== false;
  const tempCleanupEnabled = settings.temp_cleanup_enabled !== false;
  const content = `${pageHeader('设置', '修改后端实际使用的 OpenList、RSS、命名和识别配置', '<button class="primary-button" id="saveSettings">保存设置</button>')}
    <div class="settings-layout"><nav class="settings-nav"><button class="active" data-section="openlist">OpenList</button><button data-section="rss">RSS 与 Mikan</button><button data-section="rename">下载命名</button><button data-section="metadata">媒体识别</button><button data-section="completion">完结检测</button><button data-section="cleanup">临时清理</button><button data-section="llm">LLM</button><button data-section="system">系统</button></nav><div class="settings-content">
      <section class="card settings-section" data-section-panel="openlist"><div class="card-header"><div><h2 class="section-title">OpenList</h2><div class="muted">保存前会验证地址和下载目录；验证失败不会保存。</div></div></div><div class="card-body form-grid">${field('OpenList 地址', 'openlistUrl', settings.openlist_url, 'url', 'required')}${field('下载根目录', 'downloadPath', settings.download_path, 'text', 'required')}</div></section>
      <section class="card settings-section" data-section-panel="rss" hidden><div class="card-header"><div><h2 class="section-title">RSS 与 Mikan</h2><div class="muted">轮询间隔范围为 60–86400 秒。</div></div></div><div class="card-body form-grid">${field('RSS 轮询间隔（秒）', 'pollInterval', settings.poll_interval_seconds, 'number', 'min="60" max="86400" required')}${field('最大下载重试次数', 'maxRetries', settings.max_download_retries, 'number', 'min="0" max="100" required')}${field('Mikan 地址', 'mikanBaseUrl', settings.mikan_base_url, 'url', 'required')}<label class="field wide"><span>全局排除规则（多个用 | 分隔）</span><textarea id="globalExclude">${escapeHtml(settings.global_exclude_patterns || '')}</textarea></label></div></section>
      <section class="card settings-section" data-section-panel="rename" hidden><div class="card-header"><div><h2 class="section-title">下载命名</h2><div class="muted">使用后端支持的字段；保存时会执行现有格式校验。</div></div></div><div class="card-body form-grid">${field('重命名规则', 'renameFormat', settings.rename_format, 'text', 'required')}<div class="notice wide">可用字段由后端命名规划器决定；不要在这里填写虚构字段。</div></div></section>
      <section class="card settings-section" data-section-panel="metadata" hidden><div class="card-header"><div><h2 class="section-title">媒体识别</h2><div class="muted">空配置不会被前端伪装成已启用。</div></div></div><div class="card-body form-grid">${field('TMDB 语言', 'tmdbLanguage', llm.tmdb_language || 'zh-CN')}${field('元数据解析器', 'metadataProvider', llm.metadata_parser_provider || 'none')}<div class="notice wide">TMDB / 豆瓣 / LLM 的实际启用状态由后端配置和凭据决定；当前页面只保存后端已公开的配置项。</div></div></section>
      <section class="card settings-section" data-section-panel="completion" hidden><div class="card-header"><div><h2 class="section-title">完结检测</h2><div class="muted">每天在设定时间检查正在追的订阅。只有 TMDB 确认本季已播完、OpenList 已收齐全部集数，且 SmartStrm 已生成对应 .strm 时，才会自动标记完结。</div></div></div><div class="card-body form-grid"><label class="field wide"><span>自动检测 TMDB 完结并停止追番</span><input id="autoCompleteEnabled" type="checkbox" ${autoCompleteEnabled ? 'checked' : ''}></label>${field('每日检查时间（本地 HH:MM）', 'autoCompleteTime', settings.auto_complete_time || '03:08', 'text', 'placeholder="03:08" required')}${field('SmartStrm 本地 strm 根目录', 'smartstrmStrmRoot', settings.smartstrm_strm_root || '', 'text', 'placeholder="/opt/smartstrm/strm/迅雷-番"')}<div class="notice wide">SmartStrm 当前${settings.smartstrm_enabled ? '已启用' : '未启用'}。启用后必须填写可访问的 strm 根目录，目录结构需为「根目录/作品目录/Season 季号/*.strm」。未配置或目录不可访问时不会自动停追。</div><div class="button-row wide"><button class="secondary-button" id="runSeasonCompletion" type="button">立即检查完结</button><button class="ghost-button" id="dryRunSeasonCompletion" type="button">仅预览，不标记完结</button></div></div></section>
      <section class="card settings-section" data-section-panel="cleanup" hidden><div class="card-header"><div><h2 class="section-title">临时清理</h2><div class="muted">每天在设定时间检查下载根目录下的 .oani-download-tmp。进行中的任务和未满最短保留时间的目录不会删除；目录变空且没有进行中的下载时，会连同父目录一起移除。</div></div></div><div class="card-body form-grid"><label class="field wide"><span>自动清理临时下载目录 (.oani-download-tmp)</span><input id="tempCleanupEnabled" type="checkbox" ${tempCleanupEnabled ? 'checked' : ''}></label>${field('每日清理时间（本地 HH:MM）', 'tempCleanupTime', settings.temp_cleanup_time || '03:18', 'text', 'placeholder="03:18" required')}${field('最短保留时间（小时）', 'tempCleanupMinAgeHours', settings.temp_cleanup_min_age_hours ?? 24, 'number', 'min="0" max="8760" required')}<div class="notice wide">只会清理 <code>&lt;download_path&gt;/.oani-download-tmp</code>。进行中、排队中或仍有下载预留的任务目录一律跳过；无法判断年龄的未知条目也会保守跳过。</div><div class="button-row wide"><button class="secondary-button" id="runTempCleanup" type="button">立即清理</button><button class="ghost-button" id="dryRunTempCleanup" type="button">预览清理 (dry-run)</button></div></div></section>
      <section class="card settings-section" data-section-panel="llm" hidden><div class="card-header"><div><h2 class="section-title">LLM</h2><div class="muted">API Key 已配置时只显示状态，不回显密钥；密钥留空表示保持原值。可先测试当前表单，无需先保存。</div></div></div><div class="card-body form-grid">${field('提供商类型', 'llmProvider', llm.provider_type || 'openai-compatible')}${field('Base URL', 'llmBaseUrl', llm.base_url || '', 'url')}${field('模型', 'llmModel', llm.model || '')}${field('API Key', 'llmApiKey', '', 'password', llm.api_key_configured ? 'placeholder="已配置，留空保持不变"' : 'placeholder="未配置"')}<div class="button-row wide"><button class="secondary-button" id="testLlmConnection" type="button">测试连接</button></div><div id="llmTestResult" class="notice wide" hidden></div></div></section>
      <section class="card settings-section" data-section-panel="system" hidden><div class="card-header"><div><h2 class="section-title">系统</h2><div class="muted">保存设置不会自动重启服务。</div></div></div><div class="card-body"><div id="restartNotice" class="notice">如设置返回需要重启，请手动点击下面按钮。</div><div class="button-row" style="margin-top:14px"><button class="secondary-button" id="restartService">重启 op-ani</button></div></div></section>
    </div></div>`;
  renderShell('#/settings', content, settings);
  document.querySelectorAll('[data-section]').forEach((button) => button.addEventListener('click', () => { document.querySelectorAll('[data-section]').forEach((item) => item.classList.toggle('active', item === button)); document.querySelectorAll('[data-section-panel]').forEach((panel) => { panel.hidden = panel.dataset.sectionPanel !== button.dataset.section; }); }));

  document.querySelector('#saveSettings').addEventListener('click', async (event) => {
    const button = event.currentTarget;
    const payload = {
      openlist_url: document.querySelector('#openlistUrl').value.trim(),
      download_path: document.querySelector('#downloadPath').value.trim(),
      poll_interval_seconds: Number(document.querySelector('#pollInterval').value),
      max_download_retries: Number(document.querySelector('#maxRetries').value),
      mikan_base_url: document.querySelector('#mikanBaseUrl').value.trim(),
      global_exclude_patterns: document.querySelector('#globalExclude').value,
      rename_format: document.querySelector('#renameFormat').value.trim(),
      llm_provider_type: document.querySelector('#llmProvider').value.trim(),
      llm_base_url: document.querySelector('#llmBaseUrl').value.trim(),
      llm_model: document.querySelector('#llmModel').value.trim(),
      tmdb_language: document.querySelector('#tmdbLanguage').value.trim(),
      metadata_parser_provider: document.querySelector('#metadataProvider').value.trim(),
      auto_complete_enabled: document.querySelector('#autoCompleteEnabled').checked,
      auto_complete_time: document.querySelector('#autoCompleteTime').value.trim(),
      smartstrm_strm_root: document.querySelector('#smartstrmStrmRoot').value.trim(),
      temp_cleanup_enabled: document.querySelector('#tempCleanupEnabled').checked,
      temp_cleanup_time: document.querySelector('#tempCleanupTime').value.trim(),
      temp_cleanup_min_age_hours: Number(document.querySelector('#tempCleanupMinAgeHours').value),
    };
    const key = document.querySelector('#llmApiKey').value;
    if (key) payload.llm_api_key = key;
    if (!Number.isInteger(payload.poll_interval_seconds) || payload.poll_interval_seconds < 60 || payload.poll_interval_seconds > 86400) return toast('RSS 轮询间隔必须在 60–86400 秒之间', 'error');
    if (!/^([01]?\d|2[0-3]):[0-5]\d$/.test(payload.auto_complete_time)) return toast('完结检测时间必须是 HH:MM', 'error');
    if (!/^([01]?\d|2[0-3]):[0-5]\d$/.test(payload.temp_cleanup_time)) return toast('临时目录清理时间必须是 HH:MM', 'error');
    if (!Number.isInteger(payload.temp_cleanup_min_age_hours) || payload.temp_cleanup_min_age_hours < 0 || payload.temp_cleanup_min_age_hours > 8760) return toast('临时目录最短保留时间必须在 0–8760 小时之间', 'error');
    setLoading(button, true, '保存中');
    try { const result = await api.post('/api/ui/settings', payload); toast(result.message || '设置已保存'); document.querySelector('#restartNotice').className = result.requires_restart ? 'notice' : 'notice good'; document.querySelector('#restartNotice').textContent = result.requires_restart ? '设置已保存，需要手动重启 op-ani 才会完全生效。' : '设置已保存并已生效。'; }
    catch (error) { toast(error.message, 'error'); }
    finally { setLoading(button, false); }
  });
  const runCheck = async (button, dryRun) => {
    setLoading(button, true, dryRun ? '预览中' : '检查中');
    try {
      const result = await api.post('/api/ui/season-completion/check', { dry_run: dryRun });
      const completed = (result.completed || []).length;
      const would = (result.results || []).filter((item) => item.action === 'would_complete').length;
      toast(dryRun ? `预览完成：${would} 个订阅满足完结条件` : `检查完成：自动完结 ${completed} 个订阅`);
    } catch (error) { toast(error.message, 'error'); }
    finally { setLoading(button, false); }
  };
  document.querySelector('#runSeasonCompletion').addEventListener('click', (event) => runCheck(event.currentTarget, false));
  document.querySelector('#dryRunSeasonCompletion').addEventListener('click', (event) => runCheck(event.currentTarget, true));
  const runCleanup = async (button, dryRun) => {
    setLoading(button, true, dryRun ? '预览中' : '清理中');
    try {
      const result = await api.post('/api/ui/temp-cleanup/check', { dry_run: dryRun });
      const removed = (result.removed || []).length;
      const would = (result.results || []).filter((item) => item.action === 'would_remove').length;
      const skipped = (result.results || []).filter((item) => item.action === 'skipped').length;
      if (result.missing_root) toast('临时下载目录不存在，无需清理');
      else if (dryRun) toast(`预览完成：将清理 ${would} 项，跳过 ${skipped} 项${result.would_remove_root ? '，并移除空的 .oani-download-tmp' : ''}`);
      else toast(`清理完成：已删除 ${removed} 项，跳过 ${skipped} 项${result.removed_root ? '，并移除空的 .oani-download-tmp' : ''}`);
    } catch (error) { toast(error.message, 'error'); }
    finally { setLoading(button, false); }
  };
  document.querySelector('#runTempCleanup').addEventListener('click', (event) => runCleanup(event.currentTarget, false));
  document.querySelector('#dryRunTempCleanup').addEventListener('click', (event) => runCleanup(event.currentTarget, true));
  document.querySelector('#testLlmConnection').addEventListener('click', async (event) => {
    const button = event.currentTarget;
    const resultBox = document.querySelector('#llmTestResult');
    const payload = {
      provider_type: document.querySelector('#llmProvider').value.trim(),
      base_url: document.querySelector('#llmBaseUrl').value.trim(),
      model: document.querySelector('#llmModel').value.trim(),
      api_key: document.querySelector('#llmApiKey').value,
    };
    resultBox.hidden = true;
    setLoading(button, true, '测试中...');
    try {
      const result = await api.post('/api/ui/llm/test', payload);
      const ok = result.ok === true;
      resultBox.hidden = false;
      resultBox.className = ok ? 'notice good wide' : 'notice danger wide';
      resultBox.textContent = ok
        ? (result.message || `连接成功（${result.latency_ms ?? 0} ms）`)
        : (result.error || result.message || '连接失败');
    } catch (error) {
      resultBox.hidden = false;
      resultBox.className = 'notice danger wide';
      resultBox.textContent = error.message || '连接失败';
    } finally { setLoading(button, false); }
  });
  document.querySelector('#restartService').addEventListener('click', async (event) => { if (!await confirmDialog('重启 op-ani', '重启会短暂中断页面和当前扫描，确认继续吗？', '确认重启')) return; setLoading(event.currentTarget, true, '重启中'); try { const result = await api.post('/api/restart'); toast(result.message || '重启信号已发送'); } catch (error) { toast(error.message, 'error'); } finally { setLoading(event.currentTarget, false); } });
}
