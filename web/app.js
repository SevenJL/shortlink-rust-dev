const form = document.querySelector("#shorten-form");
const input = document.querySelector("#original-url");
const submit = document.querySelector("#submit");
const formMessage = document.querySelector("#form-message");
const result = document.querySelector("#result");
const shortUrl = document.querySelector("#short-url");
const copy = document.querySelector("#copy");
const open = document.querySelector("#open");
const copyMessage = document.querySelector("#copy-message");

function isHttpUrl(value) {
  try {
    return ["http:", "https:"].includes(new URL(value).protocol);
  } catch {
    return false;
  }
}

function showUrlError(message) {
  input.setAttribute("aria-invalid", "true");
  formMessage.textContent = message;
  input.focus();
}

input.addEventListener("input", () => {
  input.removeAttribute("aria-invalid");
  formMessage.textContent = "";
});

form.addEventListener("submit", async (event) => {
  event.preventDefault();
  if (submit.disabled) return;

  const url = input.value.trim();
  formMessage.textContent = "";
  input.removeAttribute("aria-invalid");
  copyMessage.textContent = "";
  result.hidden = true;

  if (!isHttpUrl(url)) {
    showUrlError("请输入完整的 HTTP 或 HTTPS 链接。");
    return;
  }

  submit.disabled = true;
  submit.textContent = "生成中…";
  input.readOnly = true;

  try {
    const response = await fetch(form.action, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ url }),
    });
    const payload = await response.json().catch(() => null);

    if (response.status === 429) {
      const wait = Number(response.headers.get("Retry-After"));
      formMessage.textContent = wait > 0 ? `请求过多，请 ${wait} 秒后重试。` : "请求过多，请稍后重试。";
      return;
    }
    if (response.status === 408) {
      formMessage.textContent = "提交超时，请重新发送。";
      return;
    }
    if (payload?.error === "invalid_url" || response.status === 413) {
      showUrlError("链接无效或过长，请检查后重试。");
      return;
    }
    const code = payload?.code;
    if (response.status !== 201 || typeof code !== "string" || !/^[a-zA-Z0-9]{6}$/.test(code)) {
      formMessage.textContent = "短链接生成失败，请稍后重试。";
      return;
    }

    shortUrl.value = new URL(`/${code}`, window.location.origin).href;
    open.href = shortUrl.value;
    result.hidden = false;
    shortUrl.focus();
  } catch {
    formMessage.textContent = "无法连接服务，请稍后重试。";
  } finally {
    input.readOnly = false;
    submit.disabled = false;
    submit.textContent = "生成短链接";
  }
});

copy.addEventListener("click", async () => {
  const value = shortUrl.value;
  try {
    await navigator.clipboard.writeText(value);
    if (!result.hidden && shortUrl.value === value) {
      copyMessage.textContent = "已复制。";
    }
  } catch {
    if (!result.hidden && shortUrl.value === value) {
      shortUrl.focus();
      shortUrl.select();
      copyMessage.textContent = "已选中链接，请手动复制。";
    }
  }
});

submit.disabled = false;
